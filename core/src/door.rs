//! The way in for other programs on this computer: the command line and AI agents.
//! There is no network port, so a web page has nothing to knock on.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
};

use crate::{Toss, agents::No, files};

const LONGEST: u64 = 1 << 20;
const PATIENCE: Duration = Duration::from_secs(5);

/// Lies in a folder that only this user can open. Whoever can read it may come in, and whoever knows the
/// secret is the real Toss, not a program that took the name of the door while Toss was closed.
#[derive(Serialize, Deserialize)]
struct Note {
    at: String,
    secret: String,
}

fn token() -> String {
    blake3::Hash::from_bytes(rand::random()).to_hex().to_string()
}

/// `caller` and `toss` are the random words each side made up for this one visit.
fn proof(secret: &str, side: &str, caller: &str, toss: &str) -> blake3::Hash {
    let key = blake3::derive_key("toss 2026 door", secret.as_bytes());
    blake3::keyed_hash(&key, format!("{side} {caller} {toss}").as_bytes())
}

/// Equal only for the right proof, and takes the same time for every wrong one.
fn proves(value: &Value, right: blake3::Hash) -> bool {
    value["proof"].as_str().and_then(|p| blake3::Hash::from_hex(p).ok()).is_some_and(|p| p == right)
}

async fn put(to: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    to.write_all(&line).await?;
    to.flush().await?;
    Ok(())
}

async fn get(from: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut line = Vec::new();
    from.take(LONGEST).read_until(b'\n', &mut line).await?;
    if line.last() != Some(&b'\n') {
        bail!("hung up");
    }
    Ok(serde_json::from_slice(&line)?)
}

/// Opens the door and answers until Toss closes. `shared` is for a server where an administrator made the
/// folder and chose, by its group, who may come in.
pub async fn serve(toss: Toss, folder: PathBuf, shared: bool) -> Result<()> {
    if !shared {
        files::private_folder(&folder)?;
    }
    let (at, mut door) = local::open(&folder, shared).await?;
    let secret = token();
    let note = folder.join("door.json");
    files::write_private(&note, &serde_json::to_vec(&Note { at, secret: secret.clone() })?)?;
    #[cfg(unix)]
    if shared {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o640))?;
    }
    let room = Arc::new(Semaphore::new(64));
    loop {
        let stream = tokio::select! {
            s = door.next() => s,
            _ = toss.closed() => break,
        };
        let Ok(stream) = stream else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let Ok(turn) = room.clone().try_acquire_owned() else { continue };
        let (toss, secret) = (toss.clone(), secret.clone());
        tokio::spawn(async move {
            let _turn = turn;
            if let Err(e) = answer(toss, stream, &secret).await {
                // Never what was asked: paths and links do not belong in a log.
                tracing::debug!("door: {}", e.root_cause());
            }
        });
    }
    let _ = std::fs::remove_file(note);
    Ok(())
}

async fn answer(toss: Toss, stream: impl AsyncRead + AsyncWrite, secret: &str) -> Result<()> {
    let (rx, mut tx) = tokio::io::split(stream);
    let mut rx = BufReader::new(rx);
    let asked = tokio::time::timeout(PATIENCE, async {
        let hello = get(&mut rx).await?;
        let theirs = hello["hello"].as_str().context("no greeting")?;
        let ours = token();
        put(&mut tx, &json!({ "nonce": ours, "proof": proof(secret, "toss", theirs, &ours).to_hex().as_str() })).await?;
        let asked = get(&mut rx).await?;
        if !proves(&asked, proof(secret, "caller", theirs, &ours)) {
            bail!("does not know the secret");
        }
        anyhow::Ok(asked)
    })
    .await??;

    let (news, mut told) = mpsc::channel::<String>(4);
    let agent = asked["agent"].as_str().unwrap_or_default().to_string();
    let what = asked["do"].as_str().unwrap_or_default().to_string();
    let work = toss.act(&agent, &what, asked["with"].clone(), news);
    tokio::pin!(work);
    let mut byte = [0u8; 1];
    let result = loop {
        tokio::select! {
            r = &mut work => break r,
            Some(line) = told.recv() => put(&mut tx, &json!({ "news": line })).await?,
            // Hanging up is how a caller says that it no longer wants to know. What was sent stays sent.
            _ = rx.read(&mut byte) => return Ok(()),
        }
    };
    let last = match result {
        Ok(v) => json!({ "ok": v }),
        Err(no) => json!({ "no": { "code": no.code, "text": no.text } }),
    };
    put(&mut tx, &last).await
}

/// The other side: asks the Toss that is running on this computer to do something.
#[derive(Clone)]
pub struct Door(pub PathBuf);

impl Door {
    async fn enter(&self, agent: &str, what: &str, with: &Value) -> Result<impl AsyncBufRead + Unpin> {
        let note: Note = serde_json::from_slice(&std::fs::read(self.0.join("door.json"))?)?;
        tokio::time::timeout(PATIENCE, async {
            let (rx, mut tx) = tokio::io::split(local::enter(&note.at).await?);
            let mut rx = BufReader::new(rx);
            let ours = token();
            put(&mut tx, &json!({ "hello": ours })).await?;
            let back = get(&mut rx).await?;
            let theirs = back["nonce"].as_str().context("no answer")?;
            if !proves(&back, proof(&note.secret, "toss", &ours, theirs)) {
                bail!("something else is behind Toss's door");
            }
            let proof = proof(&note.secret, "caller", &ours, theirs);
            put(&mut tx, &json!({ "proof": proof.to_hex().as_str(), "agent": agent, "do": what, "with": with })).await?;
            // Both halves have to live until the answer is here, because dropping them hangs up.
            anyhow::Ok(BufReader::new(tokio::io::join(rx, tx)))
        })
        .await?
    }

    pub async fn is_open(&self) -> bool {
        let Ok(b) = std::fs::read(self.0.join("door.json")) else { return false };
        let Ok(note) = serde_json::from_slice::<Note>(&b) else { return false };
        local::enter(&note.at).await.is_ok()
    }

    pub async fn call(&self, agent: &str, what: &str, with: &Value, mut news: impl FnMut(&str)) -> Result<Value, No> {
        let Ok(mut rx) = self.enter(agent, what, with).await else {
            return Err(No::new("not_running", "Toss isn't open on this computer. Ask the person to open it, then try again."));
        };
        loop {
            match get(&mut rx).await {
                Ok(mut v) if v.get("ok").is_some() => return Ok(v["ok"].take()),
                Ok(v) if v.get("no").is_some() => {
                    let text = v["no"]["text"].as_str().unwrap_or_default().to_string();
                    return Err(No { code: v["no"]["code"].as_str().unwrap_or("failed").to_string(), text });
                }
                Ok(v) => news(v["news"].as_str().unwrap_or_default()),
                Err(_) => {
                    let text = "Toss was closed while it worked on this. Look with check_transfers before you try again, or files may go out twice.";
                    return Err(No::new("lost", text));
                }
            }
        }
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};

    pub struct Listener(UnixListener);

    impl Listener {
        pub async fn next(&mut self) -> std::io::Result<UnixStream> {
            Ok(self.0.accept().await?.0)
        }
    }

    pub async fn open(folder: &Path, shared: bool) -> Result<(String, Listener)> {
        // A Mac allows 104 bytes for this path, the zero at its end included. With the app's long folder name
        // that is too short for people with long user names, so they get a short place of their own.
        let mut at = folder.join("s");
        if at.as_os_str().len() > 100 {
            let short = dirs::home_dir().context("no home folder")?.join(".toss");
            files::private_folder(&short)?;
            at = short.join(&blake3::hash(folder.as_os_str().as_encoded_bytes()).to_hex()[..8]);
        }
        // Left over from a crash. The lock on the data folder says that no other Toss is using it.
        let _ = std::fs::remove_file(&at);
        let listener = UnixListener::bind(&at).context("couldn't open the door for agents")?;
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(if shared { 0o660 } else { 0o600 }))?;
        Ok((at.to_str().context("the folder has an unusual name")?.into(), Listener(listener)))
    }

    pub async fn enter(at: &str) -> std::io::Result<UnixStream> {
        UnixStream::connect(at).await
    }
}

#[cfg(windows)]
mod local {
    use super::*;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    pub struct Listener(String, NamedPipeServer);

    impl Listener {
        pub async fn next(&mut self) -> std::io::Result<NamedPipeServer> {
            let came = self.1.connect().await;
            // The next one has to exist before this one is handed on, or callers find no pipe for a moment.
            let used = std::mem::replace(&mut self.1, ServerOptions::new().create(&self.0)?);
            came.map(|()| used)
        }
    }

    /// The name is new every time and only written in the note, so nobody can take it first. `first_pipe_instance`
    /// makes sure of that. Windows gives other users read access at most, and they are told nothing before they
    /// have proved that they know the secret.
    pub async fn open(_: &Path, _: bool) -> Result<(String, Listener)> {
        let name = format!(r"\\.\pipe\toss-{}", &token()[..32]);
        let first = ServerOptions::new().first_pipe_instance(true).create(&name)?;
        Ok((name.clone(), Listener(name, first)))
    }

    pub async fn enter(at: &str) -> std::io::Result<NamedPipeClient> {
        const BUSY: i32 = 231;
        loop {
            match ClientOptions::new().open(at) {
                Err(e) if e.raw_os_error() == Some(BUSY) => tokio::time::sleep(Duration::from_millis(50)).await,
                done => return done,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn whoever_took_the_door_learns_nothing() {
        let folder = std::env::temp_dir().join(format!("toss-door-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (at, mut fake) = local::open(&folder, false).await.unwrap();
        let note = Note { at, secret: token() };
        std::fs::write(folder.join("door.json"), serde_json::to_vec(&note).unwrap()).unwrap();
        let squatter = tokio::spawn(async move {
            let (rx, mut tx) = tokio::io::split(fake.next().await.unwrap());
            let mut rx = BufReader::new(rx);
            let hello = get(&mut rx).await.unwrap();
            put(&mut tx, &json!({ "nonce": token(), "proof": token() })).await.unwrap();
            (hello, get(&mut rx).await.is_err())
        });
        let no = Door(folder.clone()).call("x", "send_files", &json!({ "paths": ["/secret"] }), |_| {}).await.unwrap_err();
        assert_eq!(no.code, "not_running");
        let (hello, hung_up) = squatter.await.unwrap();
        assert!(hung_up && hello.get("with").is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
