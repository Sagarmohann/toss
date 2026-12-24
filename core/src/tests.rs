use std::{fs, path::Path};

use serde_json::{Value, json};

use super::*;

struct Lab(PathBuf, String);

impl Lab {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("toss-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir, format!("t{name}{}", std::process::id() % 10000))
    }

    async fn device(&self, name: &str) -> Toss {
        Toss::start(self.options(name)).await.unwrap()
    }

    fn options(&self, name: &str) -> Options {
        Options {
            home: self.0.join(name),
            downloads: self.inbox(name),
            name: name.into(),
            route: Route::LocalOnly,
            nearby: self.1.clone(),
            asks: true,
        }
    }

    fn inbox(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}-in"))
    }

    async fn pair(&self) -> (Toss, Toss) {
        let (a, b) = (self.device("a").await, self.device("b").await);
        a.add(&b.invite()).unwrap();
        until(&a, |v| v.people.iter().any(|p| p.contact && p.online)).await;
        let v = until(&b, |v| !v.joined.is_empty()).await;
        assert!(v.people.iter().all(|p| p.name != "a"), "added before anyone said yes");
        b.confirm(&v.joined[0].id, true);
        until(&b, |v| v.people.iter().any(|p| p.contact && p.name == "a" && p.online)).await;
        (a, b)
    }

    fn file(&self, name: &str, megabytes: usize) -> PathBuf {
        let path = self.0.join(name);
        let mut hash = blake3::Hasher::new().update(name.as_bytes()).finalize_xof();
        let mut data = vec![0; megabytes << 20 | 77];
        hash.fill(&mut data);
        fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn until(t: &Toss, ok: impl Fn(&View) -> bool) -> View {
    let mut changes = t.changes();
    let wait = async {
        loop {
            let v = t.view();
            if ok(&v) {
                return v;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), changes.changed()).await;
        }
    };
    match tokio::time::timeout(Duration::from_secs(25), wait).await {
        Ok(v) => v,
        Err(_) => panic!("timed out; last view: {:?}", t.view()),
    }
}

fn stage(v: &View, job: u64) -> Option<Stage> {
    v.jobs.iter().find(|j| j.id == job).map(|j| j.stage)
}

fn same(a: &Path, b: &Path) -> bool {
    fs::read(a).unwrap() == fs::read(b).unwrap()
}

async fn accept_next(t: &Toss, always: bool) {
    let v = until(t, |v| !v.offers.is_empty()).await;
    t.answer(v.offers[0].id, true, always);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_arrives_whole_and_twice_gets_a_number() {
    let lab = Lab::new("folder");
    let (a, b) = lab.pair().await;
    let folder = lab.0.join("Project");
    fs::create_dir_all(folder.join("clips/empty")).unwrap();
    fs::rename(lab.file("big.mov", 30), folder.join("clips/big.mov")).unwrap();
    for i in 0..200 {
        fs::write(folder.join(format!("clips/{i}.txt")), vec![b'x'; i]).unwrap();
    }
    for (n, name) in ["Project", "Project 2"].iter().enumerate() {
        let job = a.send(&b.id(), vec![folder.clone()]).unwrap();
        if n == 0 {
            accept_next(&b, true).await;
        }
        until(&a, |v| stage(v, job) == Some(Stage::Done)).await;
        let got = lab.inbox("b").join(name);
        assert!(same(&folder.join("clips/big.mov"), &got.join("clips/big.mov")));
        assert_eq!(fs::read(got.join("clips/199.txt")).unwrap().len(), 199);
        assert_eq!(fs::read(got.join("clips/0.txt")).unwrap().len(), 0);
        assert!(got.join("clips/empty").is_dir());
        #[cfg(target_os = "macos")]
        for marked in [got.clone(), got.join("clips"), got.join("clips/big.mov")] {
            assert!(xattr::get(&marked, "com.apple.quarantine").unwrap().is_some());
        }
    }
    assert_eq!(fs::read_dir(lab.inbox("b").join(".toss")).unwrap().count(), 0, "leftovers");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_carries_on_after_the_receiver_disappears() {
    let lab = Lab::new("resume");
    let (a, b) = lab.pair().await;
    let file = lab.file("long.mov", 600);
    let job = a.send(&b.id(), vec![file.clone()]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 150 << 20)).await;
    b.close().await;
    drop(b);
    until(&a, |v| matches!(stage(v, job), Some(Stage::Waiting | Stage::Reading | Stage::Asking))).await;

    let b = lab.device("b").await;
    // No second question, and it starts from what is already there.
    let v = until(&b, |v| !v.jobs.is_empty()).await;
    assert!(v.jobs[0].moved > 80 << 20, "started over: {}", v.jobs[0].moved);
    until(&a, |v| stage(v, job) == Some(Stage::Done)).await;
    assert!(same(&file, &lab.inbox("b").join("long.mov")));
}

#[tokio::test(flavor = "multi_thread")]
async fn it_waits_for_someone_who_is_away_even_across_a_restart() {
    let lab = Lab::new("away");
    let (a, b) = lab.pair().await;
    let to = b.id();
    b.close().await;
    until(&a, |v| v.people.iter().any(|p| p.contact && !p.online)).await;
    let file = lab.file("later.mov", 3);
    // The window calls from a thread of its own.
    let (a2, paths) = (a.clone(), vec![file.clone()]);
    std::thread::spawn(move || a2.send(&to, paths).unwrap()).join().unwrap();
    a.close().await;

    let a = lab.device("a").await;
    assert_eq!(a.view().jobs[0].stage, Stage::Waiting);
    let b = lab.device("b").await;
    accept_next(&b, false).await;
    until(&a, |v| v.jobs.iter().all(|j| j.stage == Stage::Done)).await;
    assert!(same(&file, &lab.inbox("b").join("later.mov")));
}

#[tokio::test(flavor = "multi_thread")]
async fn either_side_can_stop() {
    let lab = Lab::new("stop");
    let (a, b) = lab.pair().await;
    let file = lab.file("stop.mov", 500);
    let to = b.id();

    let job = a.send(&to, vec![file.clone()]).unwrap();
    let v = until(&b, |v| !v.offers.is_empty()).await;
    b.answer(v.offers[0].id, false, false);
    until(&a, |v| stage(v, job) == Some(Stage::Declined)).await;

    let job = a.send(&to, vec![file.clone()]).unwrap();
    until(&b, |v| !v.offers.is_empty()).await;
    a.cancel(job);
    until(&b, |v| v.offers.is_empty()).await;

    a.send(&to, vec![file.clone()]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 0)).await;
    a.cancel(a.view().jobs[0].id);
    until(&b, |v| v.jobs.is_empty()).await;

    let job = a.send(&to, vec![file.clone()]).unwrap();
    accept_next(&b, false).await;
    let v = until(&b, |v| v.jobs.iter().any(|j| j.moved > 0)).await;
    b.cancel(v.jobs[0].id);
    until(&a, |v| stage(v, job) == Some(Stage::Declined)).await;

    assert_eq!(fs::read_dir(lab.inbox("b").join(".toss")).unwrap().count(), 0, "leftovers");
    assert!(!lab.inbox("b").join("stop.mov").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_changes_is_sent_as_it_is_now() {
    let lab = Lab::new("change");
    let (a, b) = lab.pair().await;
    let folder = lab.0.join("Project");
    fs::create_dir(&folder).unwrap();
    fs::rename(lab.file("big.mov", 200), folder.join("big.mov")).unwrap();
    fs::write(folder.join("edit.aep"), vec![1; 5 << 20]).unwrap();
    let job = a.send(&b.id(), vec![folder.clone()]).unwrap();
    until(&b, |v| !v.offers.is_empty()).await;
    // Saved again before a byte of it went out, and once more while the rest is moving.
    fs::write(folder.join("edit.aep"), vec![2; 6 << 20]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 50 << 20)).await;
    fs::write(folder.join("autosave.aep"), b"new").unwrap();
    fs::write(folder.join("edit.aep"), vec![3; 5 << 20]).unwrap();
    // Nobody is asked again.
    until(&a, |v| {
        assert!(b.view().offers.is_empty(), "asked a second time");
        stage(v, job) == Some(Stage::Done)
    })
    .await;
    let got = lab.inbox("b").join("Project");
    assert!(same(&folder.join("big.mov"), &got.join("big.mov")));
    let aep = fs::read(got.join("edit.aep")).unwrap();
    assert!(aep.iter().all(|b| *b == aep[0]), "half old, half new");
    assert_eq!(fs::read_dir(lab.inbox("b").join(".toss")).unwrap().count(), 0, "leftovers");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_changed_while_they_were_away_does_not_start_over() {
    let lab = Lab::new("salvage");
    let (a, b) = lab.pair().await;
    let folder = lab.0.join("Project");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("a.aep"), b"old").unwrap();
    fs::rename(lab.file("m.mov", 300), folder.join("m.mov")).unwrap();
    let job = a.send(&b.id(), vec![folder.clone()]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 120 << 20)).await;
    b.close().await;
    fs::write(folder.join("a.aep"), vec![7; 9_000_000]).unwrap();
    fs::write(folder.join("0 new.txt"), b"hello").unwrap();

    let b = lab.device("b").await;
    let v = until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Moving)).await;
    assert!(v.offers.is_empty() && v.jobs.len() == 1, "{v:?}");
    assert!(v.jobs[0].moved > 50 << 20, "started over: {}", v.jobs[0].moved);
    until(&a, |v| stage(v, job) == Some(Stage::Done)).await;
    let got = lab.inbox("b").join("Project");
    for f in ["a.aep", "m.mov", "0 new.txt"] {
        assert!(same(&folder.join(f), &got.join(f)), "{f}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_last_word_does_not_send_everything_twice() {
    let lab = Lab::new("twice");
    let b = lab.device("b").await;
    let (_ep, conn) = rogue(&b).await;
    let file = vec![meta("once.txt", 4)];
    let (_tx, mut rx) = offer(&conn, 4, file.clone()).await;
    accept_next(&b, false).await;
    let _: Answer = wire::get(&mut rx, LARGE).await.unwrap();
    piece(&conn, 4, b"good").await;
    until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Done)).await;
    let (_tx, mut rx) = offer(&conn, 4, file).await;
    assert!(matches!(wire::get(&mut rx, LARGE).await.unwrap(), Answer::Done));
    assert!(!lab.inbox("b").join("once 2.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_meant_for_a_passing_device_does_not_wait_forever() {
    let lab = Lab::new("passing");
    let (a, b) = (lab.device("a").await, lab.device("b").await);
    let to = b.id();
    until(&a, |v| v.people.iter().any(|p| p.id == to)).await;
    let job = a.send(&to, vec![lab.file("x.mov", 1)]).unwrap();
    until(&b, |v| !v.offers.is_empty()).await;
    b.close().await;
    let v = until(&a, |v| stage(v, job) == Some(Stage::Failed)).await;
    assert_eq!((v.jobs[0].who.as_str(), v.jobs[0].error.as_deref()), ("b", Some("They left before it was sent.")));
    assert!(a.lock().saved.queue.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_cannot_keep_asking() {
    let lab = Lab::new("bother");
    let b = lab.device("b").await;
    let (_ep, conn) = rogue(&b).await;
    let mut asked = 0;
    for i in 0..8 {
        let (mut tx, mut rx) = offer(&conn, 20 + i, vec![meta("x.txt", 4)]).await;
        let answer = tokio::time::timeout(Duration::from_millis(400), wire::get::<Answer>(&mut rx, LARGE)).await;
        if matches!(answer, Ok(Ok(Answer::No))) {
            continue;
        }
        asked += 1;
        wire::put(&mut tx, &Note::Cancel).await.unwrap();
        until(&b, |v| v.offers.is_empty()).await;
    }
    assert_eq!(asked, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_does_not_stretch_to_more_and_more_files() {
    let lab = Lab::new("grow");
    let b = lab.device("b").await;
    let (_ep, conn) = rogue(&b).await;
    let mut files = vec![meta("T/0", wire::PIECE), meta("T/a", wire::PIECE)];
    let (mut tx, mut rx) = offer(&conn, 60, files.clone()).await;
    accept_next(&b, false).await;
    for (round, more) in [(1u8, "T/b"), (2, "T/c")] {
        let Answer::Yes { .. } = wire::get(&mut rx, LARGE).await.unwrap() else { panic!("no yes in round {round}") };
        if round == 1 {
            piece(&conn, 60, &vec![7; wire::PIECE as usize]).await;
            until(&b, |v| v.jobs.iter().any(|j| j.moved == wire::PIECE)).await;
        }
        wire::put(&mut tx, &Note::Changed).await.unwrap();
        files.push(meta(more, 80 << 20));
        (tx, rx) = offer(&conn, 60 + round, files.clone()).await;
    }
    // The first addition stays close to what was agreed. The second goes past it, so the person is asked.
    let v = until(&b, |v| !v.offers.is_empty()).await;
    assert_eq!(v.offers[0].size, 2 * wire::PIECE + (160 << 20));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_file_leaves_no_ghost_of_its_old_version() {
    let lab = Lab::new("ghost");
    let (a, b) = lab.pair().await;
    let file = lab.file("one.mov", 200);
    let job = a.send(&b.id(), vec![file.clone()]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 40 << 20)).await;
    fs::write(&file, vec![5; 3 << 20]).unwrap();
    // Nothing of it can be used again, so it is a new question.
    accept_next(&b, false).await;
    until(&a, |v| stage(v, job) == Some(Stage::Done)).await;
    let v = until(&b, |v| v.jobs.iter().all(|j| j.stage == Stage::Done)).await;
    assert_eq!(v.jobs.len(), 1, "{v:?}");
    assert_eq!(fs::read_dir(lab.inbox("b").join(".toss")).unwrap().count(), 0, "leftovers");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_guest_cannot_ask_or_be_trusted() {
    let lab = Lab::new("guest");
    let (a, b) = (lab.device("a").await, lab.device("b").await);
    a.add(&b.invite()).unwrap();
    let v = until(&b, |v| !v.joined.is_empty()).await;
    assert_eq!(v.joined[0].code, a.view().code);
    until(&a, |v| v.people.iter().any(|p| p.contact && p.online)).await;
    let job = a.send(&b.id(), vec![lab.file("x.mov", 1)]).unwrap();
    until(&a, |v| stage(v, job) == Some(Stage::Asking)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(b.view().offers.is_empty(), "asked before being confirmed");
    b.confirm(&a.id(), true);
    accept_next(&b, false).await;
    until(&a, |v| stage(v, job) == Some(Stage::Done)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_copy_refuses_to_start() {
    let lab = Lab::new("lock");
    let _a = lab.device("a").await;
    let again = Options { home: lab.0.join("a"), downloads: lab.inbox("a"), name: "a".into(), route: Route::LocalOnly, nearby: lab.1.clone(), asks: false };
    assert_eq!(Toss::start(again).await.err().unwrap().to_string(), "Toss is already running");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_is_too_long_gets_a_clear_answer() {
    let lab = Lab::new("long");
    let (a, b) = (lab.device("a").await, lab.device("b").await);
    let to = b.id();
    until(&a, |v| v.people.iter().any(|p| p.id == to)).await;
    let folder = lab.0.join("many");
    fs::create_dir(&folder).unwrap();
    for i in 0..14_000 {
        fs::write(folder.join(format!("{i:0150}")), b"").unwrap();
    }
    let job = a.send(&to, vec![folder]).unwrap();
    let v = until(&a, |v| stage(v, job) == Some(Stage::Failed)).await;
    assert!(v.jobs[0].error.as_ref().unwrap().starts_with("They only take this many files"), "{v:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_device_ignores_strangers_and_used_invites() {
    let lab = Lab::new("hidden");
    let b = lab.device("b").await;
    b.set_hidden(true);
    let link = b.invite();
    let a = lab.device("a").await;
    a.add(&link).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(a.view().people.iter().all(|p| !p.online), "a hidden device was found");
    // The invite does not carry an address, so without the internet they must meet on the local network.
    b.set_hidden(false);
    let v = until(&b, |v| !v.joined.is_empty()).await;
    b.confirm(&v.joined[0].id, true);

    let c = lab.device("c").await;
    until(&b, |v| v.people.iter().any(|p| p.name == "c" && !p.contact)).await;
    c.add(&link).unwrap();
    until(&c, |v| v.people.iter().any(|p| p.refused)).await;
    assert!(b.view().joined.is_empty(), "an invite worked twice");

    b.set_hidden(true);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let v = b.view();
    assert!(v.people.iter().all(|p| p.name != "c"), "a stranger can still see a hidden device");
    assert!(v.people.iter().any(|p| p.name == "a" && p.online));
}

/// A device that speaks the protocol but does not play fair.
async fn rogue(to: &Toss) -> (Endpoint, Connection) {
    let ep = Endpoint::builder(presets::N0).relay_mode(RelayMode::Disabled).clear_address_lookup().bind().await.unwrap();
    to.set_hidden(true);
    assert!(greet(&ep, to).await.is_err(), "a stranger got in while we were hidden");
    to.set_hidden(false);
    let mdns = MdnsAddressLookup::builder().service_name(&to.0.nearby).build(ep.id()).unwrap();
    ep.address_lookup().unwrap().add(mdns);
    while !to.lock().nearby.contains(&ep.id()) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let conn = greet(&ep, to).await.unwrap();
    (ep, conn)
}

async fn greet(ep: &Endpoint, to: &Toss) -> Result<Connection> {
    let mut addr = to.0.endpoint.addr();
    addr.addrs.retain(|a| matches!(a, TransportAddr::Ip(a) if is_local(&a.ip())));
    let conn = ep.connect(addr, ALPN).await?;
    let (mut tx, mut rx) = conn.open_bi().await?;
    let hello = Hello { name: "Mum\u{202e}\n".into(), platform: "x".into(), token: None, session: 1, friend: true };
    wire::put(&mut tx, &Request::Hello(hello)).await?;
    let _: Hello = wire::get(&mut rx, SMALL).await?;
    Ok(conn)
}

async fn offer(conn: &Connection, key: u8, files: Vec<wire::FileMeta>) -> (SendStream, RecvStream) {
    let (mut tx, rx) = conn.open_bi().await.unwrap();
    wire::put(&mut tx, &Request::Offer { key: [key; 16], ticket: [key; 16], manifest: Manifest { files, folders: vec![] } }).await.unwrap();
    (tx, rx)
}

async fn piece(conn: &Connection, key: u8, body: &[u8]) {
    let mut p = conn.open_uni().await.unwrap();
    wire::put(&mut p, &PieceHead { key: [key; 16], index: 0 }).await.unwrap();
    p.write_all(body).await.unwrap();
    p.finish().unwrap();
}

fn meta(path: &str, size: u64) -> wire::FileMeta {
    wire::FileMeta { path: path.into(), size, modified: 0, executable: false }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_device_gets_nowhere() {
    let lab = Lab::new("rogue");
    let b = lab.device("b").await;
    let (_ep, conn) = rogue(&b).await;
    let v = until(&b, |v| v.people.iter().any(|p| p.name == "Mum")).await;
    assert!(v.people.iter().all(|p| !p.contact), "it made itself a contact");

    // Paths that try to climb out never even reach the question.
    for bad in ["../../evil", "/tmp/evil", "a/../../evil"] {
        let (_tx, mut rx) = offer(&conn, 1, vec![meta(bad, 1)]).await;
        assert!(wire::get::<Answer>(&mut rx, LARGE).await.is_err());
        assert!(b.view().offers.is_empty());
    }

    // Pieces nobody agreed to are dropped.
    let mut tx = conn.open_uni().await.unwrap();
    wire::put(&mut tx, &PieceHead { key: [9; 16], index: 0 }).await.unwrap();
    let _ = tx.write_all(&[0; 1000]).await;

    // A second offer replaces the first question instead of adding one, and an accepted one cannot be overfilled.
    let ok = vec![meta("ok.txt", 4)];
    let (_tx, _rx) = offer(&conn, 3, vec![meta("first.txt", 4)]).await;
    until(&b, |v| v.offers.len() == 1).await;
    let (_tx2, mut rx) = offer(&conn, 2, ok).await;
    until(&b, |v| v.offers.len() == 1 && v.offers[0].title == "ok.txt").await;
    accept_next(&b, false).await;
    assert!(matches!(wire::get(&mut rx, LARGE).await.unwrap(), Answer::Yes { .. }));
    for (index, body) in [(0, "too long"), (7, "nope"), (0, "good")] {
        let mut p = conn.open_uni().await.unwrap();
        wire::put(&mut p, &PieceHead { key: [2; 16], index }).await.unwrap();
        let _ = p.write_all(body.as_bytes()).await;
        let _ = p.finish();
        let _ = p.stopped().await;
        // The same piece again is ignored until the bad one has been thrown away.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Done)).await;
    assert_eq!(fs::read(lab.inbox("b").join("ok.txt")).unwrap(), b"good");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_cannot_be_changed_after_it_was_delivered() {
    let lab = Lab::new("late");
    let b = lab.device("b").await;
    let (ep, conn) = rogue(&b).await;
    let file = vec![meta("late.txt", 4)];
    let (_tx, mut rx) = offer(&conn, 5, file.clone()).await;
    accept_next(&b, false).await;
    let _: Answer = wire::get(&mut rx, LARGE).await.unwrap();
    // Half a piece, kept open while the same transfer is offered again and completed.
    let mut held = conn.open_uni().await.unwrap();
    wire::put(&mut held, &PieceHead { key: [5; 16], index: 0 }).await.unwrap();
    held.write_all(b"go").await.unwrap();
    until(&b, |v| v.jobs.iter().any(|j| j.moved == 2)).await;
    let (_tx2, mut rx2) = offer(&conn, 5, file).await;
    // It broke off moments ago, so it goes on without a second question.
    let _: Answer = wire::get(&mut rx2, LARGE).await.unwrap();
    piece(&conn, 5, b"good").await;
    until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Done)).await;
    let _ = held.write_all(b"XX").await;
    let _ = held.finish();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fs::read(lab.inbox("b").join("late.txt")).unwrap(), b"good");

    // One device cannot pile up connections either.
    for _ in 0..8 {
        let _ = greet(&ep, &b).await;
    }
    assert!(b.lock().open.len() <= 5, "{} connections", b.lock().open.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_transfer_stays_in_sight_and_can_be_stopped() {
    let lab = Lab::new("paused");
    let (a, b) = lab.pair().await;
    a.send(&b.id(), vec![lab.file("long.mov", 500)]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 60 << 20)).await;
    a.close().await;
    until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Waiting && !j.sending)).await;
    b.close().await;

    let b = lab.device("b").await;
    let v = b.view();
    assert!(v.jobs[0].stage == Stage::Waiting && v.jobs[0].moved > 0 && v.jobs[0].title == "long.mov");
    b.cancel(v.jobs[0].id);
    while fs::read_dir(lab.inbox("b").join(".toss")).unwrap().count() > 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}


#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn both_sides_hear_when_downloads_is_off_limits() {
    use std::os::unix::fs::PermissionsExt;
    let lab = Lab::new("denied");
    let (a, b) = lab.pair().await;
    assert!(!lab.inbox("b").exists(), "Downloads was touched before anything arrived");
    fs::create_dir(lab.inbox("b")).unwrap();
    fs::set_permissions(lab.inbox("b"), fs::Permissions::from_mode(0o500)).unwrap();
    let job = a.send(&b.id(), vec![lab.file("x.mov", 1)]).unwrap();
    accept_next(&b, false).await;
    let v = until(&a, |v| stage(v, job) == Some(Stage::Failed)).await;
    assert_eq!(v.jobs[0].error.as_deref(), Some("They couldn't save it."));
    let v = until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Failed)).await;
    assert!(v.jobs[0].error.as_ref().unwrap().contains("Downloads"));
}

async fn act(t: &Toss, what: &str, with: Value) -> Result<Value, agents::No> {
    let (news, _told) = mpsc::channel(4);
    t.act("Tester", what, with, news).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_needs_a_click_until_the_person_says_always() {
    let lab = Lab::new("agent");
    let (a, b) = lab.pair().await;
    b.set_trusted(&a.id(), true);
    let out = lab.0.join("work/out");
    fs::create_dir_all(&out).unwrap();
    fs::rename(lab.file("film.mov", 5), out.join("film.mov")).unwrap();
    let film = json!({ "to": "b", "paths": [out.join("film.mov")], "seconds": 1 });

    // The very first question, then nothing about people before the answer.
    assert_eq!(act(&a, "list_people", json!({ "seconds": 0 })).await.unwrap_err().code, "waiting_for_approval");
    a.answer_agent(a.view().asks[0].id, true, false);
    b.let_agents(true);

    let v = act(&a, "send_files", film.clone()).await.unwrap();
    assert_eq!(v["state"], "waiting_for_approval");
    a.answer_agent(a.view().asks[0].id, true, true);
    let v = act(&a, "check_transfers", json!({ "transfer": v["transfer"], "seconds": 20 })).await.unwrap();
    assert_eq!(v["state"], "delivered");
    let got = act(&b, "wait_for_files", json!({ "from": "a", "seconds": 5 })).await.unwrap();
    assert!(same(&out.join("film.mov"), Path::new(got["files"][0]["saved"][0].as_str().unwrap())));
    // Nothing new since then.
    let more = act(&b, "wait_for_files", json!({ "after": got["after"], "seconds": 0 })).await.unwrap();
    assert_eq!(more["files"], json!([]));

    // Always means without a click, but not for something that looks like a key.
    let again = act(&a, "send_files", json!({ "to": "b", "paths": [out.join("film.mov")], "seconds": 20 })).await.unwrap();
    assert_eq!(again["state"], "delivered");
    fs::write(out.join(".env"), "TOKEN=1").unwrap();
    let v = act(&a, "send_files", json!({ "to": "b", "paths": [&out], "seconds": 0 })).await.unwrap();
    assert_eq!(v["state"], "waiting_for_approval");
    let ask = a.view().asks[0].clone();
    assert_eq!((ask.worries, ask.always), (vec![".env".to_string()], None));
    a.answer_agent(ask.id, false, false);
    assert_eq!(act(&a, "check_transfers", json!({ "transfer": v["transfer"] })).await.unwrap()["state"], "refused_here");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_reach_keys_strangers_or_the_list() {
    let lab = Lab::new("never");
    let (a, b) = lab.pair().await;
    a.let_agents(true);
    for path in [lab.0.join("a/key"), lab.0.join("a"), dirs::home_dir().unwrap(), "/".into()] {
        let no = act(&a, "send_files", json!({ "to": "b", "paths": [path], "seconds": 5 })).await.unwrap_err();
        assert!(["never", "wrong_input"].contains(&no.code.as_str()), "{}", no.text);
    }
    assert_eq!(act(&a, "send_files", json!({ "to": "Bob", "paths": ["/x"] })).await.unwrap_err().code, "nobody");
    for what in ["answer", "confirm", "set_trusted", "allow", "remove", "add_person", "make_invite_link"] {
        assert_eq!(act(&a, what, json!({})).await.unwrap_err().code, "wrong_input");
    }
    drop(b);
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_a_permission_back_stops_what_still_waits() {
    let lab = Lab::new("back");
    let (a, b) = lab.pair().await;
    a.let_agents(true);
    let out = lab.0.join("work/out");
    fs::create_dir_all(&out).unwrap();
    fs::rename(lab.file("film.mov", 5), out.join("film.mov")).unwrap();
    b.close().await;
    until(&a, |v| v.people.iter().all(|p| !p.online)).await;

    let film = json!({ "to": "b", "paths": [out.join("film.mov")], "seconds": 0 });
    let first = act(&a, "send_files", film.clone()).await.unwrap();
    a.answer_agent(a.view().asks[0].id, true, true);
    let second = act(&a, "send_files", film.clone()).await.unwrap();
    let state = async |t: &Value| act(&a, "check_transfers", json!({ "transfer": t["transfer"], "seconds": 0 })).await.map(|v| v["state"].clone()).map_err(|n| n.code);
    assert_eq!(state(&first).await.unwrap(), "waits_until_they_are_online");
    assert_eq!(state(&second).await.unwrap(), "waits_until_they_are_online");

    // Without the rule, only what was clicked goes on. With agents switched off, that ends as well.
    a.forget_rule(0);
    assert_eq!(state(&first).await.unwrap(), "waits_until_they_are_online");
    assert_eq!(state(&second).await.unwrap_err(), "gone");
    a.let_agents(false);
    assert!(a.view().jobs.is_empty());
    assert_eq!(act(&a, "send_files", film.clone()).await.unwrap_err().code, "not_allowed");

    // Three times no is enough for a while.
    a.let_agents(true);
    for _ in 0..3 {
        assert_eq!(act(&a, "send_files", film.clone()).await.unwrap()["state"], "waiting_for_approval");
        a.answer_agent(a.view().asks[0].id, false, false);
    }
    assert_eq!(act(&a, "send_files", film).await.unwrap_err().code, "refused_here");
    assert!(a.view().asks.is_empty());
}

/// Stands in for a phone, whose files are only reached through the system.
struct Shelf(PathBuf);

impl Documents for Shelf {
    fn list(&self, uri: &str) -> std::io::Result<Vec<Entry>> {
        let root = self.0.join(uri);
        let mut out = vec![Entry { path: String::new(), uri: uri.into(), size: 0, modified: 0, folder: true }];
        for e in fs::read_dir(&root)? {
            let (e, name) = e.map(|e| (e.path(), e.file_name().into_string().unwrap()))?;
            // Phones often give another time in the list than the file itself has.
            out.push(Entry { path: name.clone(), uri: format!("{uri}/{name}"), size: e.metadata()?.len(), modified: 5_000_000_000, folder: false });
        }
        Ok(out)
    }
    fn open(&self, uri: &str) -> std::io::Result<fs::File> {
        fs::File::open(self.0.join(uri))
    }
    fn publish(&self, paths: &[PathBuf]) {
        assert!(paths.iter().all(|p| p.exists()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sends_a_folder_it_can_only_open_through_the_system() {
    let lab = Lab::new("phone");
    let (a, b) = lab.pair().await;
    a.close().await;
    drop(a);
    fs::create_dir_all(lab.0.join("Trip")).unwrap();
    fs::rename(lab.file("long.mp4", 300), lab.0.join("Trip/long.mp4")).unwrap();
    fs::write(lab.0.join("Trip/note.txt"), "hello").unwrap();

    let shelf = Arc::new(Shelf(lab.0.clone()));
    let phone = Toss::start_with(lab.options("a"), Some(shelf.clone())).await.unwrap();
    until(&phone, |v| v.people.iter().any(|p| p.online)).await;
    phone.send_items(&b.id(), vec![Item::Document { uri: "Trip".into(), name: "Trip".into() }]).unwrap();
    accept_next(&b, false).await;
    until(&b, |v| v.jobs.iter().any(|j| j.moved > 60 << 20)).await;
    phone.close().await;
    drop(phone);

    // What was waiting is still known after a restart, and goes on instead of starting over.
    let phone = Toss::start_with(lab.options("a"), Some(shelf)).await.unwrap();
    assert_eq!(phone.waiting_documents(), ["Trip"]);
    until(&b, |v| v.jobs.iter().any(|j| j.stage == Stage::Done)).await;
    assert!(same(&lab.0.join("Trip/long.mp4"), &lab.inbox("b").join("Trip/long.mp4")));
    assert_eq!(fs::read(lab.inbox("b").join("Trip/note.txt")).unwrap(), b"hello");
}

#[test]
fn a_queue_from_before_phones_still_loads() {
    let old: Vec<Item> = serde_json::from_str(r#"["/Users/sam/film.mov"]"#).unwrap();
    assert_eq!(old, [Item::Path("/Users/sam/film.mov".into())]);
    let new = vec![Item::Document { uri: "content://x".into(), name: "IMG".into() }];
    assert_eq!(serde_json::from_str::<Vec<Item>>(&serde_json::to_string(&new).unwrap()).unwrap(), new);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_device_is_neither_called_nor_answered() {
    let lab = Lab::new("block");
    let (a, b) = lab.pair().await;
    a.block(&b.id());
    let v = until(&a, |v| v.people.is_empty()).await;
    assert_eq!((v.blocked[0].name.as_str(), v.blocked[0].code.as_str()), ("b", b.view().code.as_str()));
    until(&b, |v| v.people.iter().all(|p| !p.online)).await;
    // The other side still has them in its list, and keeps trying.
    b.send(&a.id(), vec![lab.file("x", 1)]).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(a.view().people.is_empty() && a.view().offers.is_empty());
    assert!(b.view().people.iter().all(|p| !p.online));
    a.close().await;
    drop(a);
    let a = lab.device("a").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(a.view().people.is_empty(), "forgotten after a restart");
    a.unblock(&b.view().code);
    until(&a, |v| v.people.iter().any(|p| p.nearby && !p.contact)).await;
}

#[test]
fn only_addresses_of_the_same_network_are_beside_each_other() {
    let yes = [("192.168.1.18", "192.168.1.2"), ("::ffff:10.0.0.5", "10.0.0.9"), ("2401:db8:1:2::5", "2401:db8:1:2:aaaa::1")];
    let no = [("192.168.1.18", "192.168.2.2"), ("203.0.113.5", "203.0.113.9"), ("2401:db8:1:2::5", "2401:db8:1:3::1"), ("10.0.0.5", "2401:db8::1"), ("::1", "::1")];
    for ((a, b), right) in yes.iter().map(|p| (p, true)).chain(no.iter().map(|p| (p, false))) {
        assert_eq!(beside(&a.parse().unwrap(), &b.parse().unwrap()), right, "{a} {b}");
    }
}
