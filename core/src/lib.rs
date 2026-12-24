//! Toss sends files straight from one device to another, nearby or far away.

pub mod agents;
pub mod cli;
pub mod door;
mod files;
mod mcp;
mod store;
#[cfg(test)]
mod tests;
mod wire;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use agents::{Ask, AskView, By, Ended, RuleView};
use anyhow::{Context, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
pub use files::{Documents, Entry, Item};
use files::{Layout, Source, Staging};
use iroh::{
    Endpoint, EndpointId, RelayMode, TransportAddr, Watcher,
    address_lookup::{self, AddressLookup, EndpointData},
    endpoint::{ConnectOptions, Connection, ConnectionError, IncomingAddr, QuicTransportConfig, RecvStream, SendStream, VarInt, presets},
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::{StreamExt, boxed::BoxStream};
use noq_proto::congestion;
use serde::Serialize;
use store::{Blocked, Contact, Invite, Queued, Saved, clean_name};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use wire::{ALPN, Answer, Hello, Key, LARGE, Manifest, Note, PieceHead, Request, SMALL};

pub const NEARBY: &str = "toss";
const LANES: usize = 8;
const BLOCK: usize = 1024 * 1024;
const STALLED: Duration = Duration::from_secs(120);
/// How long someone nearby may be gone before what was meant for them is given up.
const LEFT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
const INVITE_DAYS: u64 = 3;
/// Told to someone whose invite link was already used or is too old.
const USED_LINK: u32 = 2;
/// How many devices that are not in the list may be connected at once.
const STRANGERS: usize = 24;

pub struct Options {
    pub home: PathBuf,
    pub downloads: PathBuf,
    pub name: String,
    pub route: Route,
    /// Only devices using the same word find each other nearby. Normally `NEARBY`.
    pub nearby: String,
    /// Whether there is a window, or a person at a terminal, to ask before an agent sends something.
    pub asks: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Route {
    /// The local network when both are on it, else straight over the internet, else a relay.
    #[default]
    Best,
    /// Never use the internet.
    LocalOnly,
    /// Only to test how the slowest route behaves.
    RelayOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Counting files.
    Reading,
    /// The other person is away; it starts by itself when they are back.
    Waiting,
    /// Waiting for them to press Accept.
    Asking,
    Moving,
    Done,
    Declined,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: u64,
    pub peer: String,
    /// The other side's name, also when they are no longer around.
    pub who: String,
    pub sending: bool,
    pub title: String,
    pub stage: Stage,
    pub size: u64,
    pub moved: u64,
    /// Bytes per second.
    pub rate: u64,
    pub error: Option<String>,
    /// Where received files are.
    pub saved: Vec<PathBuf>,
    /// Sending: links inside folders, which are left out. Receiving: files that virus protection took away.
    pub skipped: usize,
    /// The agent that asked for it.
    pub by: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonView {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub nearby: bool,
    pub online: bool,
    pub contact: bool,
    pub trusted: bool,
    /// The connection has to go through a relay, which is slower.
    pub relayed: bool,
    /// Their invite link no longer works, so they need to send a new one.
    pub refused: bool,
    /// Tells apart people with the same name.
    pub tag: Option<String>,
}

/// Someone used an invite link. The person says whether that is who they sent it to.
#[derive(Debug, Clone, Serialize)]
pub struct JoinedView {
    pub id: String,
    pub name: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OfferView {
    pub id: u64,
    pub peer: String,
    pub name: String,
    pub contact: bool,
    pub title: String,
    pub files: usize,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub name: String,
    /// This device's own code, for others to compare.
    pub code: String,
    pub hidden: bool,
    pub people: Vec<PersonView>,
    pub jobs: Vec<JobView>,
    pub offers: Vec<OfferView>,
    pub joined: Vec<JoinedView>,
    /// What agents want to do and may not without a click.
    pub asks: Vec<AskView>,
    pub agents: Option<bool>,
    pub rules: Vec<RuleView>,
    pub blocked: Vec<Blocked>,
}

struct Peer {
    name: String,
    platform: String,
    conn: Connection,
    /// It is known whether they are near, so sending can begin.
    settled: bool,
}

struct Job {
    view: JobView,
    peer: EndpointId,
    moved: Arc<AtomicU64>,
    /// Set once pieces move, to work out the speed.
    clock: Option<(Instant, u64)>,
    stop: Option<watch::Sender<bool>>,
    running: bool,
    /// Where a paused transfer keeps what already arrived.
    kept: Option<PathBuf>,
    /// When it last moved something.
    active: Option<Instant>,
}

struct Offer {
    view: OfferView,
    reply: oneshot::Sender<(bool, bool)>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    peers: HashMap<EndpointId, Peer>,
    /// Every open connection, with the other side's session.
    open: Vec<(EndpointId, u64, Connection)>,
    nearby: HashSet<EndpointId>,
    /// Devices whose connection turned out to stay on the local network, whether they announced themselves or not.
    close_by: HashMap<EndpointId, Instant>,
    dialing: HashSet<EndpointId>,
    jobs: Vec<Job>,
    offers: Vec<Offer>,
    arriving: HashMap<(EndpointId, Key), Arc<Arriving>>,
    /// Transfers being dealt with, so the same one is never handled twice at once.
    slots: HashMap<(EndpointId, Key), watch::Sender<bool>>,
    /// Offers being read or carried out, per device.
    handling: HashMap<EndpointId, usize>,
    /// Devices that are shaking hands right now, by where they come from.
    knocking: HashMap<String, usize>,
    /// Strangers who were turned down a moment ago.
    declined: HashMap<EndpointId, Instant>,
    /// Questions that came to nothing, per person in the list, and under `None` for all strangers together.
    /// Too many of them, and whoever it was has to wait.
    bother: HashMap<Option<EndpointId>, Vec<Instant>>,
    quiet_until: HashMap<Option<EndpointId>, Instant>,
    /// Transfers that broke off after they were accepted. They may go on without a new question.
    broke_off: HashMap<EndpointId, Instant>,
    refused: HashSet<EndpointId>,
    next: u64,
    asks: Vec<Ask>,
    said_no: HashSet<u64>,
    /// How the last transfers ended, for agents that ask later.
    ended: VecDeque<Ended>,
    ended_count: u64,
    /// When agents sent something without a click.
    free_sends: Vec<Instant>,
    /// When the person said no to an agent, and when they were asked.
    refusals: Vec<Instant>,
    asked: Vec<Instant>,
}

struct Inner {
    endpoint: Endpoint,
    home: PathBuf,
    downloads: PathBuf,
    nearby: String,
    asks: bool,
    documents: Option<Arc<dyn Documents>>,
    /// Counts how often a phone said that its network changed.
    moves: AtomicU64,
    /// Fires when the search for nearby devices has to start over.
    elsewhere: watch::Sender<()>,
    session: u64,
    /// Lets the window's own thread start work here.
    runtime: tokio::runtime::Handle,
    state: Mutex<State>,
    changed: watch::Sender<()>,
    /// Held while running, so that no second copy uses the same folder.
    lock: Mutex<Option<std::fs::File>>,
}

#[derive(Clone)]
pub struct Toss(Arc<Inner>);

/// One transfer coming in.
struct Arriving {
    staging: Staging,
    pieces: Mutex<Pieces>,
    moved: Arc<AtomicU64>,
    /// Told when a piece is complete, or when one fails for good.
    events: mpsc::UnboundedSender<Result<()>>,
    /// Set when this attempt ends. Nothing may touch the files after that.
    over: watch::Sender<bool>,
    saving: Mutex<()>,
    /// Files being written. Opening them again for every piece would make virus scanners look every time.
    open: Mutex<HashMap<usize, Arc<std::fs::File>>>,
}

struct Slot(Toss, (EndpointId, Key), watch::Receiver<bool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().slots.remove(&self.1);
    }
}

/// Counts something for as long as it lives.
struct Count(Toss, Box<dyn Fn(&mut State) + Send>);

impl Drop for Count {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        (self.1)(&mut s);
    }
}

/// Local discovery that can really be switched off. iroh keeps every service it was ever given, so it gets
/// this one, once, and the part that announces us is swapped inside it.
#[derive(Debug, Clone, Default)]
struct Nearby(Arc<Mutex<(Option<MdnsAddressLookup>, Option<EndpointData>)>>);

impl Nearby {
    fn set(&self, mdns: Option<MdnsAddressLookup>) {
        let mut now = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(m), Some(data)) = (&mdns, &now.1) {
            m.publish(data);
        }
        now.0 = mdns;
    }
}

impl AddressLookup for Nearby {
    fn publish(&self, data: &EndpointData) {
        let mut now = self.0.lock().unwrap_or_else(|e| e.into_inner());
        now.1 = Some(data.clone());
        if let Some(m) = &now.0 {
            m.publish(data);
        }
    }

    fn resolve(&self, id: EndpointId) -> Option<BoxStream<Result<address_lookup::Item, address_lookup::Error>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).0.as_ref()?.resolve(id)
    }
}

struct Pieces {
    have: Vec<u8>,
    busy: HashSet<u32>,
    left: u32,
    touched: BTreeSet<usize>,
}

/// How a connection behaves. Two ways of finding the right speed, because each is poor where the other is good.
/// Measured with 1 GB between a Mac and a Windows laptop on one Wi-Fi: 73 against 4 MB/s for the first. On an
/// imitated line with 30 ms and one lost packet in a thousand, the second is several times faster.
fn transport(near: bool) -> Result<QuicTransportConfig> {
    // Roomy windows keep a fast line full even when the other side is on another continent. A phone has less
    // memory to spare, and no line that needs more.
    const ROOM: u32 = if cfg!(target_os = "android") { 32 << 20 } else { 96 << 20 };
    let config = QuicTransportConfig::builder()
        .max_concurrent_uni_streams(VarInt::from_u32(LANES as u32 * 4))
        .max_concurrent_bidi_streams(VarInt::from_u32(4))
        .stream_receive_window(VarInt::from_u32(16 << 20))
        .receive_window(VarInt::from_u32(ROOM))
        .send_window(ROOM as u64)
        .keep_alive_interval(Duration::from_secs(4))
        .max_idle_timeout(Some(Duration::from_secs(15).try_into()?));
    Ok(if near {
        config.congestion_controller_factory(Arc::new(congestion::CubicConfig::default()))
    } else {
        config.congestion_controller_factory(Arc::new(congestion::Bbr3Config::default()))
    }
    .build())
}

/// Windows wakes programs only every 16 ms unless asked for better, and even then not while their window is
/// hidden. Sending at an even pace over a long line needs about 2 ms.
#[cfg(windows)]
struct FineClock;

#[cfg(windows)]
impl FineClock {
    fn new() -> Self {
        use windows_sys::Win32::{
            Media::timeBeginPeriod,
            System::Threading::{
                GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
            },
        };
        let keep = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: `keep` lives through the call and its size is given. Older versions of Windows only return an error.
        unsafe {
            timeBeginPeriod(1);
            SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, (&raw const keep).cast(), size_of_val(&keep) as u32);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for FineClock {
    fn drop(&mut self) {
        // SAFETY: matches the call in `new`.
        unsafe { windows_sys::Win32::Media::timeEndPeriod(1) };
    }
}

fn has(bits: &[u8], i: u32) -> bool {
    bits.get(i as usize / 8).is_some_and(|b| b >> (i % 8) & 1 == 1)
}

fn is_local(addr: &std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(a) => a.is_private() || a.is_link_local() || a.is_loopback(),
        std::net::IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(a) => a.is_private() || a.is_link_local() || a.is_loopback(),
            None => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
        },
    }
}

/// How long it is remembered that someone was found to be near. Enough to set up the connection once more. After
/// that they may have gone home, where the setting for near would be slow.
const CLOSE_BY: Duration = Duration::from_secs(60);

/// At home, IPv4 addresses share all but the last number, and IPv6 addresses their first half.
fn beside(a: &std::net::IpAddr, b: &std::net::IpAddr) -> bool {
    match (a.to_canonical(), b.to_canonical()) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) => a.is_private() && a.octets()[..3] == b.octets()[..3],
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(b)) => !a.is_loopback() && a.segments()[..4] == b.segments()[..4],
        _ => false,
    }
}

impl State {
    /// In the list, and confirmed.
    fn knows(&self, id: &EndpointId) -> bool {
        self.saved.contacts.iter().any(|c| c.id == *id && !c.unconfirmed)
    }

    fn blocks(&self, id: &EndpointId) -> bool {
        !self.saved.blocked.is_empty() && self.saved.blocked.iter().any(|b| b.code == store::code(id))
    }

    fn is_near(&self, id: &EndpointId) -> bool {
        self.nearby.contains(id) || self.close_by.get(id).is_some_and(|t| t.elapsed() < CLOSE_BY)
    }

    fn name_of(&self, id: &EndpointId) -> String {
        let contact = self.saved.contacts.iter().find(|c| c.id == *id).map(|c| &c.name);
        contact.or_else(|| self.peers.get(id).map(|p| &p.name)).cloned().unwrap_or_else(|| "Someone".into())
    }

    fn strangers(&self) -> usize {
        self.peers.keys().filter(|id| self.saved.contacts.iter().all(|c| c.id != **id)).count()
    }

    /// Closes every connection to these devices, not only the newest.
    fn hang_up(&mut self, whom: impl Fn(&EndpointId) -> bool) {
        self.peers.retain(|id, _| !whom(id));
        self.open.retain(|(id, _, conn)| {
            let gone = whom(id);
            if gone {
                conn.close(VarInt::from_u32(0), b"goodbye");
            }
            !gone
        });
    }
}

impl Toss {
    pub async fn start(options: Options) -> Result<Self> {
        Self::start_with(options, None).await
    }

    /// On a phone, files are reached through the system instead of by path.
    pub async fn start_with(options: Options, documents: Option<Arc<dyn Documents>>) -> Result<Self> {
        std::fs::create_dir_all(&options.home)?;
        let key = store::key(&options.home)?;
        let lock = store::lock(&options.home)?;
        let mut saved = store::load(&options.home)?;
        if saved.name.is_empty() {
            saved.name = clean_name(&options.name);
        }
        // Someone who was only nearby may never come back, and there is no way to stop what is not shown.
        let known: HashSet<_> = saved.contacts.iter().map(|c| c.id).collect();
        saved.queue.retain(|q| known.contains(&q.to));
        store::save(&options.home, &saved)?;

        let mut builder = Endpoint::builder(presets::N0)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .transport_config(transport(false)?);
        match options.route {
            Route::Best => {}
            Route::LocalOnly => builder = builder.relay_mode(RelayMode::Disabled).clear_address_lookup(),
            Route::RelayOnly => builder = builder.clear_ip_transports(),
        }
        let endpoint = builder.bind().await.context("couldn't open a network connection")?;
        let inner = Inner {
            endpoint,
            home: options.home,
            downloads: options.downloads,
            nearby: options.nearby,
            asks: options.asks,
            documents,
            moves: AtomicU64::new(0),
            elsewhere: watch::Sender::new(()),
            session: rand::random(),
            runtime: tokio::runtime::Handle::current(),
            state: Mutex::new(State { saved, next: 1, ..State::default() }),
            changed: watch::Sender::new(()),
            lock: Mutex::new(Some(lock)),
        };
        let me = Self(Arc::new(inner));
        {
            let mut s = me.lock();
            for q in s.saved.queue.clone() {
                s.next = s.next.max(q.job + 1);
                let mut job = new_job(q.job, q.to, s.name_of(&q.to), true, title_of(&q.paths), Stage::Waiting);
                job.view.by = q.by.map(|b| b.agent);
                s.jobs.push(job);
            }
        }
        for (id, p) in me.tidy().await {
            let mut s = me.lock();
            let job = s.next;
            s.next += 1;
            let who = s.name_of(&id);
            s.jobs.push(paused_job(job, id, who, p.title, p.size, p.moved, p.dir));
        }
        tokio::spawn(me.clone().accept_loop());
        tokio::spawn(me.clone().nearby_loop());
        tokio::spawn(me.clone().keep_in_touch());
        tokio::spawn(me.clone().measure());
        Ok(me)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&self) {
        self.0.changed.send_replace(());
    }

    fn save(&self, s: &State) {
        if let Err(e) = store::save(&self.0.home, &s.saved) {
            tracing::error!("couldn't save: {e:#}");
        }
    }

    /// Fires whenever `view` would return something new.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    /// Whether the computer should stay awake: something moves, or broke off lately and goes on by itself.
    pub fn is_busy(&self) -> bool {
        self.lock().jobs.iter().any(|j| match j.view.stage {
            Stage::Moving => true,
            Stage::Reading | Stage::Asking | Stage::Waiting => {
                j.active.is_some_and(|t| t.elapsed() < Duration::from_secs(1800))
            }
            _ => false,
        })
    }

    /// Whether closing Toss now would interrupt something. A short break counts too, as when a phone changes from
    /// Wi-Fi to mobile data.
    pub fn is_sharing(&self) -> bool {
        self.lock().jobs.iter().any(|j| match j.view.stage {
            Stage::Reading | Stage::Asking | Stage::Moving => true,
            Stage::Waiting => j.active.is_some_and(|t| t.elapsed() < Duration::from_secs(120)),
            _ => false,
        })
    }

    pub fn id(&self) -> String {
        self.0.endpoint.id().to_string()
    }

    pub fn home(&self) -> &Path {
        &self.0.home
    }

    pub async fn closed(&self) {
        self.0.endpoint.closed().await;
    }

    /// Hangs up, and waits until half-finished transfers have noted how far they got.
    pub async fn close(&self) {
        self.0.endpoint.close().await;
        let deadline = Instant::now() + Duration::from_secs(8);
        while !self.lock().slots.is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.0.lock.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Clears away half-finished transfers nobody will finish, and returns those of people in the list.
    async fn tidy(&self) -> Vec<(EndpointId, files::Paused)> {
        if !self.lock().saved.received {
            return vec![];
        }
        let downloads = self.0.downloads.clone();
        let all = tokio::task::spawn_blocking(move || files::paused(&downloads)).await.unwrap_or_default();
        let s = self.lock();
        let (known, others): (Vec<_>, Vec<_>) = all
            .into_iter()
            .filter_map(|p| Some((p.peer.parse::<EndpointId>().ok()?, p)))
            .partition(|(id, _)| s.saved.contacts.iter().any(|c| c.id == *id));
        for (_, p) in others.into_iter().filter(|(_, p)| p.age > Duration::from_secs(86400)) {
            self.0.runtime.spawn_blocking(move || std::fs::remove_dir_all(p.dir));
        }
        known
    }

    // ---- What a person can do ----

    pub fn view(&self) -> View {
        let s = self.lock();
        let mut people: Vec<PersonView> = Vec::new();
        for c in s.saved.contacts.iter().filter(|c| !c.unconfirmed) {
            let peer = s.peers.get(&c.id);
            people.push(PersonView {
                id: c.id.to_string(),
                name: c.name.clone(),
                platform: c.platform.clone(),
                nearby: peer.is_some_and(|p| s.nearby.contains(&c.id) || self.is_near_now(&p.conn)),
                online: peer.is_some(),
                contact: true,
                trusted: c.trusted,
                relayed: peer.is_some_and(|p| relayed(&p.conn)),
                refused: s.refused.contains(&c.id),
                tag: None,
            });
        }
        for (id, p) in &s.peers {
            if s.saved.contacts.iter().all(|c| c.id != *id) {
                people.push(PersonView {
                    id: id.to_string(),
                    name: p.name.clone(),
                    platform: p.platform.clone(),
                    nearby: true,
                    online: true,
                    contact: false,
                    trusted: false,
                    relayed: false,
                    refused: false,
                    tag: None,
                });
            }
        }
        // Anyone can call themselves anything, so equal names always show which is which.
        let mut names: HashMap<String, usize> = HashMap::new();
        for p in &people {
            *names.entry(look_alike(&p.name)).or_default() += 1;
        }
        for p in people.iter_mut().filter(|p| names[&look_alike(&p.name)] > 1) {
            p.tag = Some(p.id[..4].to_uppercase());
        }
        people.sort_by_key(|p| (!p.contact, !p.nearby, !p.online, p.name.to_lowercase(), p.id.clone()));
        let jobs = s
            .jobs
            .iter()
            .map(|j| JobView { moved: j.moved.load(Relaxed).min(j.view.size), ..j.view.clone() })
            .collect();
        let offers = s.offers.iter().map(|o| {
            let mut view = o.view.clone();
            if let Some(tag) = people.iter().find(|p| p.id == view.peer).and_then(|p| p.tag.as_ref()) {
                view.name = format!("{} {tag}", view.name);
            }
            view
        });
        let offers = offers.collect();
        let who = |id: &EndpointId, name: String| match people.iter().find(|p| p.id == id.to_string()).and_then(|p| p.tag.as_ref()) {
            Some(tag) => format!("{name} {tag}"),
            None => name,
        };
        let asks = s.asks.iter().map(|a| {
            let mut view = a.view.clone();
            if let agents::What::Send { to, .. } = &a.what {
                view.who = who(to, view.who);
            }
            view
        });
        let asks = asks.collect();
        let rules = s.saved.agents.rules.iter().map(|r| RuleView { from: agents::short_place(&r.from).into(), to: who(&r.to, s.name_of(&r.to)) });
        let rules = rules.collect();
        View {
            offers,
            name: s.saved.name.clone(),
            code: store::code(&self.0.endpoint.id()),
            hidden: s.saved.hidden,
            people,
            jobs,
            joined: s
                .saved
                .contacts
                .iter()
                .filter(|c| c.unconfirmed)
                .map(|c| JoinedView { id: c.id.to_string(), name: c.name.clone(), code: store::code(&c.id) })
                .collect(),
            asks,
            agents: s.saved.agents.allowed,
            rules,
            blocked: s.saved.blocked.clone(),
        }
    }

    pub fn send(&self, to: &str, paths: Vec<PathBuf>) -> Result<u64> {
        self.send_items(to, paths.into_iter().map(Item::Path).collect())
    }

    /// Documents that still wait to be sent. A phone can let go of the others.
    pub fn waiting_documents(&self) -> Vec<String> {
        let s = self.lock();
        let uris = s.saved.queue.iter().flat_map(|q| &q.paths).filter_map(|i| if let Item::Document { uri, .. } = i { Some(uri.clone()) } else { None });
        uris.collect()
    }

    /// The news of a change comes several times in a row, and what counts is where the device is once that is over.
    /// A phone's own system has to tell us.
    pub fn network_changed(&self) {
        let me = self.clone();
        let turn = self.0.moves.fetch_add(1, Relaxed) + 1;
        self.0.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if me.0.moves.load(Relaxed) == turn {
                me.0.endpoint.network_change().await;
                me.0.elsewhere.send_replace(());
            }
        });
    }

    pub fn send_items(&self, to: &str, paths: Vec<Item>) -> Result<u64> {
        let to: EndpointId = to.parse().context("unknown person")?;
        if paths.is_empty() {
            bail!("choose something to send");
        }
        let mut s = self.lock();
        let id = s.number();
        self.queue(&mut s, id, to, paths, None);
        drop(s);
        self.touch();
        self.run_queue(to);
        Ok(id)
    }

    fn queue(&self, s: &mut State, id: u64, to: EndpointId, paths: Vec<Item>, by: Option<By>) {
        s.jobs.retain(|j| j.peer != to || !finished(j.view.stage));
        let mut job = new_job(id, to, s.name_of(&to), true, title_of(&paths), Stage::Waiting);
        job.view.by = by.as_ref().map(|b| b.agent.clone());
        s.jobs.push(job);
        s.saved.queue.push(Queued { job: id, to, paths, ticket: rand::random(), by });
        self.save(s);
    }

    pub fn answer(&self, offer: u64, yes: bool, always: bool) {
        let mut s = self.lock();
        if let Some(i) = s.offers.iter().position(|o| o.view.id == offer) {
            let o = s.offers.remove(i);
            if !yes && let Ok(id) = o.view.peer.parse() {
                s.declined.insert(id, Instant::now());
            }
            let _ = o.reply.send((yes, always));
        }
        drop(s);
        self.touch();
    }

    /// Stops a running or waiting transfer, or clears a finished one.
    pub fn cancel(&self, job: u64) {
        let mut s = self.lock();
        s.saved.queue.retain(|q| q.job != job);
        self.save(&s);
        if let Some(i) = s.jobs.iter().position(|j| j.view.id == job) {
            let j = s.jobs.remove(i);
            if let Some(stop) = j.stop {
                stop.send_replace(true);
            }
            if let (Some(dir), false) = (j.kept, j.running) {
                self.0.runtime.spawn_blocking(move || std::fs::remove_dir_all(dir));
            }
        }
        drop(s);
        self.touch();
    }

    pub fn invite(&self) -> String {
        let token: Key = rand::random();
        let mut s = self.lock();
        s.saved.invites.retain(|i| i.until > store::now());
        s.saved.invites.push(Invite { token, until: store::now() + INVITE_DAYS * 86400 });
        self.save(&s);
        store::make_link(self.0.endpoint.id(), token, &s.saved.name)
    }

    pub fn add(&self, link: &str) -> Result<String> {
        let (id, token, name) = store::read_link(link)?;
        if id == self.0.endpoint.id() {
            bail!("That's your own link. Send it to someone else.");
        }
        let mut s = self.lock();
        // Pasting someone's link is a clear wish to reach them.
        s.saved.blocked.retain(|b| b.code != store::code(&id));
        match s.saved.contacts.iter_mut().find(|c| c.id == id) {
            Some(c) => c.token = Some(token),
            None => s.saved.contacts.push(Contact {
                id,
                name: name.clone(),
                platform: String::new(),
                trusted: false,
                token: Some(token),
                unconfirmed: false,
            }),
        }
        s.refused.remove(&id);
        // Say hello again so they learn about the invite.
        s.hang_up(|who| *who == id);
        self.save(&s);
        drop(s);
        self.touch();
        self.dial(id);
        Ok(name)
    }

    /// Neither calls this device nor answers it, and doesn't show it. Works from either side.
    pub fn block(&self, person: &str) {
        let Ok(id) = person.parse::<EndpointId>() else { return };
        let mut s = self.lock();
        if !s.blocks(&id) {
            let blocked = Blocked { code: store::code(&id), name: s.name_of(&id) };
            s.saved.blocked.push(blocked);
        }
        s.nearby.remove(&id);
        drop(s);
        self.remove(person);
    }

    pub fn unblock(&self, code: &str) {
        let mut s = self.lock();
        s.saved.blocked.retain(|b| b.code != code);
        self.save(&s);
        drop(s);
        // Finds everyone nearby again, this one included.
        self.0.elsewhere.send_replace(());
        self.touch();
    }

    pub fn remove(&self, person: &str) {
        let Ok(id) = person.parse::<EndpointId>() else { return };
        let mut s = self.lock();
        s.saved.contacts.retain(|c| c.id != id);
        s.saved.queue.retain(|q| q.to != id);
        // Added again later, they would otherwise get files without a click.
        s.saved.agents.rules.retain(|r| r.to != id);
        s.asks.retain(|a| !matches!(&a.what, agents::What::Send { to, .. } if *to == id));
        s.jobs.retain(|j| j.peer != id);
        s.hang_up(|who| *who == id);
        self.save(&s);
        // What they agreed to earlier ends here too.
        s.broke_off.remove(&id);
        if s.saved.received {
            let (downloads, who) = (self.0.downloads.clone(), id.to_string());
            self.0.runtime.spawn_blocking(move || files::forget(&downloads, &who));
        }
        drop(s);
        self.touch();
    }

    /// Puts a nearby device in the list for good.
    pub fn keep(&self, person: &str) {
        if let Ok(id) = person.parse() {
            self.befriend(id);
            self.touch();
        }
    }

    /// Says whether someone who used an invite link is the right person.
    pub fn confirm(&self, person: &str, right: bool) {
        if !right {
            return self.remove(person);
        }
        let Ok(id) = person.parse::<EndpointId>() else { return };
        let mut s = self.lock();
        if let Some(c) = s.saved.contacts.iter_mut().find(|c| c.id == id) {
            c.unconfirmed = false;
        }
        self.save(&s);
        drop(s);
        self.touch();
    }

    pub fn set_trusted(&self, person: &str, trusted: bool) {
        let Ok(id) = person.parse::<EndpointId>() else { return };
        let mut s = self.lock();
        if let Some(c) = s.saved.contacts.iter_mut().find(|c| c.id == id) {
            c.trusted = trusted;
        }
        self.save(&s);
        drop(s);
        self.touch();
    }

    pub fn rename_me(&self, name: &str) {
        let mut s = self.lock();
        s.saved.name = clean_name(name);
        self.save(&s);
        drop(s);
        self.touch();
    }

    /// Hidden devices don't announce themselves on the local network and refuse strangers.
    pub fn set_hidden(&self, hidden: bool) {
        let mut s = self.lock();
        s.saved.hidden = hidden;
        self.save(&s);
        if hidden {
            let known: HashSet<_> = s.saved.contacts.iter().map(|c| c.id).collect();
            s.hang_up(|who| !known.contains(who));
        }
        drop(s);
        self.touch();
    }

    // ---- Finding and greeting each other ----

    async fn accept_loop(self) {
        // Anyone can knock, but only a few at a time, and one address cannot take every place.
        let door = Arc::new(Semaphore::new(64));
        while let Some(incoming) = self.0.endpoint.accept().await {
            let Ok(permit) = door.clone().try_acquire_owned() else {
                incoming.refuse();
                continue;
            };
            let from = match incoming.remote_addr() {
                IncomingAddr::Ip(a) => a.ip().to_string(),
                IncomingAddr::Relay { endpoint_id, .. } => endpoint_id.to_string(),
                _ => String::new(),
            };
            let near = self.is_near(&incoming.remote_addr());
            let Some(knock) = self.count(8, move |s, by| tally(&mut s.knocking, &from, by)) else {
                incoming.refuse();
                continue;
            };
            let me = self.clone();
            tokio::spawn(async move {
                let greeted = tokio::time::timeout(Duration::from_secs(15), async {
                    let conn = if near {
                        let config = me.0.endpoint.create_server_config_builder(vec![ALPN.to_vec()]);
                        incoming.accept_with(Arc::new(config.set_transport_config(transport(true)?).build()))?.await?
                    } else {
                        incoming.await?
                    };
                    let result = me.greet_back(&conn).await;
                    if result.is_err() {
                        conn.close(VarInt::from_u32(1), b"not allowed");
                    }
                    result.map(|(hello, told)| (conn, hello, told))
                });
                let greeted = greeted.await;
                drop((permit, knock));
                match greeted {
                    Ok(Ok((conn, hello, told))) => {
                        me.connected(conn, hello, told, near).await;
                    }
                    Ok(Err(e)) => tracing::debug!("turned away: {e:#}"),
                    Err(_) => tracing::debug!("turned away: too slow"),
                }
            });
        }
    }

    fn is_near(&self, from: &IncomingAddr) -> bool {
        match from {
            IncomingAddr::Ip(a) => self.is_near_ip(&a.ip()),
            IncomingAddr::Relay { endpoint_id, .. } => self.lock().is_near(endpoint_id),
            _ => false,
        }
    }

    fn is_near_ip(&self, ip: &std::net::IpAddr) -> bool {
        is_local(ip) || self.is_beside(ip)
    }

    /// Whether an address belongs to a network this device is on as well.
    fn is_beside(&self, ip: &std::net::IpAddr) -> bool {
        self.0.endpoint.addr().addrs.iter().any(|own| matches!(own, TransportAddr::Ip(own) if beside(&own.ip(), ip)))
    }

    /// Somebody counts as nearby if they announce themselves here, or if the connection itself never leaves this
    /// network. Many routers pass announcements between Wi-Fi and cable in one direction only.
    fn is_here(&self, s: &State, conn: &Connection) -> bool {
        s.nearby.contains(&conn.remote_id())
            || conn.paths().iter().any(|p| matches!(p.remote_addr(), TransportAddr::Ip(a) if self.is_beside(&a.ip())))
    }

    /// Whether the way in use right now stays on the local network.
    fn is_near_now(&self, conn: &Connection) -> bool {
        conn.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), TransportAddr::Ip(a) if self.is_near_ip(&a.ip())))
    }

    async fn greet_back(&self, conn: &Connection) -> Result<(Hello, Option<Key>)> {
        let id = conn.remote_id();
        let (mut tx, mut rx) = conn.accept_bi().await?;
        let Request::Hello(mut hello) = wire::get(&mut rx, SMALL).await? else { bail!("no greeting") };
        hello.name = clean_name(&hello.name);
        hello.platform = clean_name(&hello.platform);
        let friend = self.admit(conn, &hello)?;
        let (name, token) = self.introduce(id);
        wire::put(&mut tx, &Hello { name, platform: platform(), token, session: self.0.session, friend }).await?;
        tx.finish()?;
        Ok((hello, token))
    }

    /// Decides whether a device that just introduced itself may stay. Returns whether it is in the list.
    fn admit(&self, conn: &Connection, hello: &Hello) -> Result<bool> {
        let id = conn.remote_id();
        let mut s = self.lock();
        if s.blocks(&id) {
            bail!("blocked");
        }
        let invited = hello.token.and_then(|t| {
            let i = s.saved.invites.iter().position(|i| i.token == t && i.until > store::now())?;
            Some(s.saved.invites.remove(i))
        });
        if invited.is_some() && s.saved.contacts.iter().all(|c| c.id != id) {
            s.saved.contacts.push(Contact {
                id,
                name: hello.name.clone(),
                platform: hello.platform.clone(),
                trusted: false,
                token: None,
                unconfirmed: true,
            });
        }
        if invited.is_some() {
            self.save(&s);
        }
        let friend = s.saved.contacts.iter().any(|c| c.id == id);
        if !friend {
            if hello.token.is_some() {
                conn.close(VarInt::from_u32(USED_LINK), b"used link");
                bail!("a used invite link");
            }
            // A private address alone says nothing, because every network has those.
            if s.saved.hidden || !self.is_here(&s, conn) {
                bail!("a stranger from far away");
            }
            if s.strangers() >= STRANGERS {
                bail!("too many strangers");
            }
        }
        Ok(friend)
    }

    /// Our name, and the invite they gave us if they have not confirmed it yet.
    fn introduce(&self, to: EndpointId) -> (String, Option<Key>) {
        let s = self.lock();
        (s.saved.name.clone(), s.saved.contacts.iter().find(|c| c.id == to).and_then(|c| c.token))
    }

    /// Notes that they turned down our invite link.
    fn check_refusal(&self, conn: &Connection) {
        if let Some(ConnectionError::ApplicationClosed(c)) = conn.close_reason()
            && c.error_code == VarInt::from_u32(USED_LINK)
        {
            let id = conn.remote_id();
            let mut s = self.lock();
            if let Some(c) = s.saved.contacts.iter_mut().find(|c| c.id == id) {
                c.token = None;
            }
            s.refused.insert(id);
            self.save(&s);
            drop(s);
            self.touch();
        }
    }

    fn dial(&self, id: EndpointId) {
        let mut s = self.lock();
        let contact = s.saved.contacts.iter().find(|c| c.id == id);
        let (friend, token) = (contact.is_some(), contact.and_then(|c| c.token));
        if s.saved.hidden && !friend || s.blocks(&id) {
            return;
        }
        if id == self.0.endpoint.id() || s.peers.contains_key(&id) || !s.dialing.insert(id) {
            return;
        }
        let near = s.is_near(&id);
        let hello = Hello { name: s.saved.name.clone(), platform: platform(), token, session: self.0.session, friend };
        drop(s);
        let me = self.clone();
        self.0.runtime.spawn(async move {
            let greeted = tokio::time::timeout(Duration::from_secs(12), async {
                let config = ConnectOptions::new().with_transport_config(transport(near)?);
                let conn = me.0.endpoint.connect_with_opts(id, ALPN, config).await?.await?;
                let (mut tx, mut rx) = conn.open_bi().await?;
                wire::put(&mut tx, &Request::Hello(hello)).await?;
                tx.finish()?;
                let back = wire::get(&mut rx, SMALL).await;
                me.check_refusal(&conn);
                let mut back: Hello = back?;
                back.name = clean_name(&back.name);
                back.platform = clean_name(&back.platform);
                me.admit(&conn, &back)?;
                anyhow::Ok((conn, back))
            });
            let greeted = greeted.await;
            me.lock().dialing.remove(&id);
            // Asking again at once only helps when nobody answered.
            // The long form also names the cause: "connection lost: closed by peer: not allowed".
            let turned_down = matches!(&greeted, Ok(Err(e)) if format!("{e:#}").contains("closed by peer"));
            match greeted {
                Ok(Ok((conn, hello))) => return me.connected(conn, hello, token, near).await,
                Ok(Err(e)) => tracing::debug!("{} is away: {e:#}", id.fmt_short()),
                Err(_) => tracing::debug!("{} is away", id.fmt_short()),
            }
            // It showed up nearby while this call was still trying an old address.
            if !turned_down && me.lock().nearby.contains(&id) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                me.dial(id);
            }
        });
    }

    /// Runs for as long as the connection lives.
    /// `told` is the invite we showed them in our greeting.
    async fn connected(&self, conn: Connection, hello: Hello, told: Option<Key>, near: bool) {
        let id = conn.remote_id();
        {
            let mut s = self.lock();
            // They were added while the two devices were still greeting each other. Start over, with the invite.
            if s.saved.contacts.iter().any(|c| c.id == id && c.token.is_some() && c.token != told) {
                drop(s);
                conn.close(VarInt::from_u32(0), b"again");
                return self.dial(id);
            }
            if let Some(c) = s.saved.contacts.iter_mut().find(|c| c.id == id) {
                // The name stays as it was when they were added, so nobody can turn into someone else later.
                c.platform = hello.platform.clone();
                if hello.friend {
                    c.token = None;
                    s.refused.remove(&id);
                }
                self.save(&s);
            } else if s.saved.hidden || !self.is_here(&s, &conn) {
                // Hidden or removed while the two devices were still greeting each other.
                return conn.close(VarInt::from_u32(0), b"hidden");
            }
            // They started again, so whatever ran before is gone. Waiting for it to time out would only cost time.
            s.open.retain(|(who, session, old)| {
                let gone = *who == id && *session != hello.session;
                if gone {
                    old.close(VarInt::from_u32(0), b"restarted");
                }
                !gone
            });
            // Both sides may dial at once, which makes two. More than a few is somebody trying to fill the memory.
            while s.open.iter().filter(|(who, ..)| *who == id).count() >= 4 {
                if let Some(i) = s.open.iter().position(|(who, ..)| *who == id) {
                    s.open.remove(i).2.close(VarInt::from_u32(0), b"too many");
                }
            }
            s.open.push((id, hello.session, conn.clone()));
            s.peers.insert(id, Peer { name: hello.name, platform: hello.platform, conn: conn.clone(), settled: near });
        }
        self.touch();
        if near {
            self.run_queue(id);
        } else {
            self.0.runtime.spawn(self.clone().check_distance(conn.clone()));
        }
        let me = self.clone();
        let pieces = conn.clone();
        tokio::spawn(async move {
            while let Ok(rx) = pieces.accept_uni().await {
                let me = me.clone();
                tokio::spawn(async move { me.take_piece(id, rx).await });
            }
        });
        while let Ok((tx, rx)) = conn.accept_bi().await {
            let me = self.clone();
            let conn = conn.clone();
            let Some(turn) = self.count(3, move |s, by| tally(&mut s.handling, &id, by)) else { continue };
            tokio::spawn(async move {
                let _turn = turn;
                if let Err(e) = me.receive(conn, tx, rx).await {
                    tracing::debug!("offer ended: {e:#}");
                }
            });
        }
        self.check_refusal(&conn);
        {
            let mut s = self.lock();
            s.open.retain(|(_, _, c)| c.stable_id() != conn.stable_id());
            if s.peers.get(&id).is_some_and(|p| p.conn.stable_id() == conn.stable_id()) {
                s.peers.remove(&id);
            }
        }
        self.touch();
        self.after_leaving(id).await;
    }

    /// A connection is set up before it is known which way it will go. If it turns out to stay at home, it starts
    /// over with the setting for that, which is many times faster there.
    async fn check_distance(self, conn: Connection) {
        let id = conn.remote_id();
        let mine = |s: &State| s.peers.get(&id).is_some_and(|p| p.conn.stable_id() == conn.stable_id());
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.is_near_now(&conn) {
                let mut s = self.lock();
                s.close_by.insert(id, Instant::now());
                if mine(&s) {
                    s.hang_up(|who| *who == id);
                    drop(s);
                    self.dial(id);
                }
                return;
            }
        }
        {
            let mut s = self.lock();
            s.close_by.remove(&id);
            if mine(&s)
                && let Some(p) = s.peers.get_mut(&id)
            {
                p.settled = true;
            }
        }
        self.run_queue(id);
    }

    /// Someone who is not in the list has no place in the window once they are gone, so what was meant for
    /// them must not wait unseen and go out by itself some other day.
    async fn after_leaving(&self, id: EndpointId) {
        tokio::time::sleep(LEFT).await;
        let mut s = self.lock();
        if s.peers.contains_key(&id) || s.saved.contacts.iter().any(|c| c.id == id) {
            return;
        }
        let before = s.saved.queue.len();
        s.saved.queue.retain(|q| q.to != id);
        if s.saved.queue.len() != before {
            self.save(&s);
        }
        for j in s.jobs.iter_mut().filter(|j| j.peer == id && j.view.sending && !finished(j.view.stage)) {
            j.view.stage = Stage::Failed;
            j.view.error = Some("They left before it was sent.".into());
        }
        drop(s);
        self.touch();
    }

    async fn nearby_loop(self) {
        let mut hidden = self.lock().saved.hidden;
        let mut changes = self.changes();
        let mut elsewhere = self.0.elsewhere.subscribe();
        let home = |a: &iroh::EndpointAddr| a.ip_addrs().map(|a| a.ip()).filter(|ip| ip.is_ipv4() && is_local(ip)).collect::<BTreeSet<_>>();
        let mut addrs = self.0.endpoint.watch_addr();
        let mut here = home(&addrs.get());
        let service = Nearby::default();
        if let Ok(lookup) = self.0.endpoint.address_lookup() {
            lookup.add(service.clone());
        }
        loop {
            let found = MdnsAddressLookup::builder().service_name(&self.0.nearby).advertise(!hidden).build(self.0.endpoint.id());
            let mdns = match found {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("can't look for nearby devices: {e:#}");
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
            };
            let mut events = mdns.subscribe().await;
            service.set(Some(mdns));
            loop {
                tokio::select! {
                    event = events.next() => match event {
                        Some(DiscoveryEvent::Discovered { endpoint_info, .. }) => {
                            let id = endpoint_info.endpoint_id;
                            let mut s = self.lock();
                            if s.blocks(&id) {
                                continue;
                            }
                            if s.nearby.len() < 256 {
                                s.nearby.insert(id);
                            }
                            drop(s);
                            self.dial(id);
                        }
                        Some(DiscoveryEvent::Expired { endpoint_id }) => {
                            self.lock().nearby.remove(&endpoint_id);
                        }
                        Some(_) => {}
                        None => break,
                    },
                    _ = self.0.endpoint.closed() => return,
                    // Out of the dock and onto Wi-Fi, for example.
                    Ok(now) = addrs.updated() => {
                        let now = home(&now);
                        if now != here {
                            here = now;
                            self.network_changed();
                        }
                    }
                    // The search joined the old network and would stay deaf on the new one.
                    _ = elsewhere.changed() => {
                        self.lock().nearby.clear();
                        service.set(None);
                        break;
                    }
                    _ = changes.changed() => {
                        let now = self.lock().saved.hidden;
                        if now != hidden {
                            hidden = now;
                            service.set(None);
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn keep_in_touch(self) {
        for round in 0u32.. {
            if self.0.endpoint.is_closed() {
                return;
            }
            let ids: Vec<_> = {
                let s = self.lock();
                // Whoever comes online calls the others, so there is no need to keep asking for people who are away.
                let waited_for = |id: &EndpointId| s.saved.queue.iter().any(|q| q.to == *id);
                let far = s.saved.contacts.iter().map(|c| c.id).filter(|id| round < 5 || round.is_multiple_of(5) || waited_for(id));
                far.chain(s.nearby.iter().copied()).collect()
            };
            for id in ids {
                self.dial(id);
            }
            if round.is_multiple_of(1800) {
                self.tidy().await;
            }
            tokio::time::sleep(Duration::from_secs(12)).await;
        }
    }

    /// Keeps the speed current while something moves.
    async fn measure(self) {
        while !self.0.endpoint.is_closed() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let mut s = self.lock();
            let mut live = false;
            for j in s.jobs.iter_mut().filter(|j| j.view.stage == Stage::Moving) {
                live = true;
                let moved = j.moved.load(Relaxed);
                if let Some((then, before)) = j.clock {
                    let secs = then.elapsed().as_secs_f64();
                    let now = moved.saturating_sub(before) as f64 / secs;
                    let old = j.view.rate as f64;
                    j.view.rate = if old == 0.0 { now } else { old * 0.8 + now * 0.2 } as u64;
                }
                j.active = Some(Instant::now());
                j.clock = Some((Instant::now(), moved));
            }
            drop(s);
            if live {
                self.touch();
            }
        }
    }

    /// Adds one to a count, and takes it off again when the result is dropped. `None` if it is full.
    fn count(&self, limit: usize, tally: impl Fn(&mut State, isize) -> usize + Send + 'static) -> Option<Count> {
        let now = tally(&mut self.lock(), 1);
        let count = Count(self.clone(), Box::new(move |s| _ = tally(s, -1)));
        (now <= limit).then_some(count)
    }

    fn with_job(&self, id: u64, f: impl FnOnce(&mut Job)) {
        let mut s = self.lock();
        if let Some(j) = s.jobs.iter_mut().find(|j| j.view.id == id) {
            f(j);
        }
        drop(s);
        self.touch();
    }

    // ---- Sending ----

    /// Starts everything waiting for this person, one after another.
    fn run_queue(&self, to: EndpointId) {
        let mut s = self.lock();
        let conn = match s.peers.get(&to) {
            Some(p) if p.settled => p.conn.clone(),
            Some(_) => return,
            None => {
                drop(s);
                return self.dial(to);
            }
        };
        if s.jobs.iter().any(|j| j.peer == to && j.view.sending && j.running) {
            return;
        }
        let Some(next) = s.saved.queue.iter().find(|q| q.to == to).cloned() else { return };
        let (stop, stopped) = watch::channel(false);
        let Some(job) = s.jobs.iter_mut().find(|j| j.view.id == next.job) else { return };
        job.running = true;
        job.stop = Some(stop);
        job.view.stage = Stage::Reading;
        job.view.error = None;
        let moved = job.moved.clone();
        drop(s);
        self.touch();
        let me = self.clone();
        self.0.runtime.spawn(async move {
            let id = next.job;
            // A folder that is being worked on: offer it again with the files as they are now. The rest is not sent twice.
            let mut quick = 0;
            let result = loop {
                let began = Instant::now();
                let last = quick >= 4;
                let result = me.give(&conn, &next, moved.clone(), stopped.clone()).await;
                let changed = result.as_ref().is_err_and(|e| e.is::<files::Changed>());
                if !changed || last || conn.close_reason().is_some() || *stopped.borrow() {
                    break result;
                }
                quick = if began.elapsed() < Duration::from_secs(30) { quick + 1 } else { 0 };
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            // Losing the connection is not a failure: it carries on when they are back.
            let lost = result.is_err() && conn.close_reason().is_some();
            {
                let mut s = me.lock();
                // Dropped from the queue in the meantime, because they left for good.
                let lost = lost && s.saved.queue.iter().any(|q| q.job == id);
                if !lost {
                    s.saved.queue.retain(|q| q.job != id);
                    me.save(&s);
                }
                if let Some(j) = s.jobs.iter_mut().find(|j| j.view.id == id) {
                    j.running = false;
                    j.stop = None;
                    j.clock = None;
                    j.view.rate = 0;
                    match result {
                        Ok(stage) => j.view.stage = stage,
                        Err(_) if lost => j.view.stage = Stage::Waiting,
                        Err(e) => {
                            j.view.stage = Stage::Failed;
                            j.view.error = Some(plain(&e));
                        }
                    }
                    let ended = finished(j.view.stage).then(|| j.view.clone());
                    if let Some(job) = ended {
                        s.log(job);
                    }
                }
            }
            me.touch();
            if lost {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            me.run_queue(to);
        });
    }

    async fn give(&self, conn: &Connection, q: &Queued, moved: Arc<AtomicU64>, mut stopped: watch::Receiver<bool>) -> Result<Stage> {
        let paths = q.paths.clone();
        self.with_job(q.job, |j| j.view.stage = Stage::Reading);
        let by = q.by.clone();
        let (rules, own) = (self.lock().rules_for(&q.to), self.0.home.clone());
        let documents = self.0.documents.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let scan = files::scan(&paths, documents.as_deref())?;
            if let Some(by) = &by {
                agents::still_fine(&paths, &scan.manifest, by, &rules, &own)?;
            }
            anyhow::Ok(scan)
        });
        let files::Scan { manifest, sources, skipped } = scanned.await??;
        if *stopped.borrow() {
            return Ok(Stage::Done);
        }
        let layout = Layout::new(&manifest)?;
        let key: Key = blake3::hash(&postcard::to_stdvec(&manifest)?).as_bytes()[..16].try_into()?;
        moved.store(0, Relaxed);
        self.with_job(q.job, |j| {
            j.view.title = files::title(&manifest);
            j.view.size = layout.total;
            j.view.skipped = skipped;
            j.view.stage = Stage::Asking;
        });

        let (mut tx, mut rx) = conn.open_bi().await?;
        // If they turn down a list for its length, they stop reading it, and their answer says why.
        let offered = wire::put(&mut tx, &Request::Offer { key, ticket: q.ticket, manifest: manifest.clone() }).await;
        if offered.is_err() && conn.close_reason().is_some() {
            offered?;
        }
        let answer = tokio::select! {
            a = wire::get::<Answer>(&mut rx, LARGE) => a?,
            _ = wanted(&mut stopped) => {
                let _ = wire::put(&mut tx, &Note::Cancel).await;
                let _ = tx.finish();
                let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
                return Ok(Stage::Done);
            }
        };
        let have = match answer {
            Answer::Yes { have } => have,
            Answer::No => return Ok(Stage::Declined),
            Answer::CantSave => bail!("they couldn't save it"),
            Answer::TooMany => bail!("they only take this many files from people in their list. Ask them to add you, or zip the folder"),
            Answer::Done => {
                moved.store(layout.total, Relaxed);
                return Ok(Stage::Done);
            }
            Answer::NoSpace { free } => bail!("they only have {} free", size_text(free)),
        };
        self.with_job(q.job, |j| j.view.stage = Stage::Moving);

        let todo: Vec<u32> = (0..wire::pieces(layout.total)).filter(|i| !has(&have, *i)).collect();
        #[cfg(windows)]
        let _clock = FineClock::new();
        let work = Arc::new(Outgoing { conn: conn.clone(), key, manifest, sources, documents: self.0.documents.clone(), layout, todo, next: AtomicU64::new(0) });
        let mut lanes = tokio::task::JoinSet::new();
        for _ in 0..LANES {
            lanes.spawn(work.clone().lane());
        }
        let mut notes = listen(rx);
        let mut broken: Option<anyhow::Error> = None;
        let mut give_up = Instant::now();
        let mut cancelled = false;
        let result = loop {
            tokio::select! {
                note = notes.recv() => match note {
                    Some(Note::Progress(n)) => moved.store(n, Relaxed),
                    Some(Note::Done) => {
                        moved.store(work.layout.total, Relaxed);
                        break Ok(Stage::Done);
                    }
                    Some(Note::Cancel) => break Ok(Stage::Declined),
                    Some(Note::Failed | Note::Changed) => break Err(anyhow!("they couldn't save it")),
                    None => break Err(broken.unwrap_or_else(|| anyhow!("the other device stopped"))),
                },
                Some(lane) = lanes.join_next(), if broken.is_none() => {
                    if let Err(e) = lane? {
                        // When they stop, their reason arrives a moment after the pieces break.
                        let ours = e.is::<files::Changed>();
                        give_up = Instant::now() + if ours { Duration::ZERO } else { Duration::from_secs(3) };
                        broken = Some(e);
                    }
                }
                _ = tokio::time::sleep_until(give_up.into()), if broken.is_some() => break Err(broken.unwrap()),
                _ = wanted(&mut stopped) => {
                    cancelled = true;
                    break Ok(Stage::Done);
                }
            }
        };
        lanes.shutdown().await;
        let last = match &result {
            _ if cancelled => Some(Note::Cancel),
            // Also when it gives up: what arrived stays useful for the next time.
            Err(e) if e.is::<files::Changed>() => Some(Note::Changed),
            Err(_) if conn.close_reason().is_none() => Some(Note::Failed),
            _ => None,
        };
        if let Some(note) = last {
            let _ = wire::put(&mut tx, &note).await;
        }
        let _ = tx.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
        result
    }

    fn befriend(&self, id: EndpointId) {
        let mut s = self.lock();
        if s.saved.contacts.iter().any(|c| c.id == id) {
            return;
        }
        if let Some((name, platform)) = s.peers.get(&id).map(|p| (p.name.clone(), p.platform.clone())) {
            s.saved.contacts.push(Contact { id, name, platform, trusted: false, token: None, unconfirmed: false });
            self.save(&s);
        }
    }

    // ---- Receiving ----

    async fn receive(&self, conn: Connection, mut tx: SendStream, mut rx: RecvStream) -> Result<()> {
        let peer = conn.remote_id();
        let contact = self.lock().knows(&peer);
        let limit = if contact { LARGE } else { LARGE / 8 };
        let offer = tokio::time::timeout(Duration::from_secs(30), wire::get(&mut rx, limit)).await?;
        if offer.as_ref().is_err_and(|e| e.is::<wire::TooLong>()) {
            return reply(&mut tx, Answer::TooMany).await;
        }
        let Request::Offer { key, ticket, manifest } = offer? else { bail!("unexpected message") };
        let mut notes = listen(rx);
        let total = files::check(&manifest)?;
        let who = peer.to_string();
        if self.lock().saved.arrived.contains(&ticket) {
            return reply(&mut tx, Answer::Done).await;
        }
        let (slot, mut replaced) = self.take_slot((peer, key)).await?;
        // The attempt before this one may have finished while this one was waiting for it.
        if self.lock().saved.arrived.contains(&ticket) {
            return reply(&mut tx, Answer::Done).await;
        }

        // Someone who used an invite link has to be confirmed before they can ask anything.
        let mut changes = self.changes();
        while self.lock().saved.contacts.iter().any(|c| c.id == peer && c.unconfirmed) {
            tokio::select! {
                _ = changes.changed() => {}
                _ = notes.recv() => bail!("withdrawn"),
                _ = wanted(&mut replaced) => bail!("withdrawn"),
            }
        }

        let downloads = self.0.downloads.clone();
        let (used, contact, recent) = {
            let s = self.lock();
            let recent = s.broke_off.get(&peer).is_some_and(|t| t.elapsed() < Duration::from_secs(300));
            (s.saved.received, s.knows(&peer), recent)
        };
        let (resumed, continues) = if !used {
            (None, false)
        } else {
            let (d, w, m) = (downloads.clone(), who.clone(), manifest.clone());
            tokio::task::spawn_blocking(move || {
                let same = Staging::resume(&d, &w, &key, &m);
                let continues = same.is_some() || files::continues(&d, &w, &m);
                (same, continues)
            })
            .await?
        };
        // What was accepted and broke off carries on without a second question.
        let agreed = continues && (contact || recent);
        if !agreed && !self.ask(peer, &manifest, total, &mut notes, &mut replaced).await? {
            return reply(&mut tx, Answer::No).await;
        }
        // Room that other running transfers still need is not free, except on Windows, where it is already set aside.
        let spoken_for: u64 = if cfg!(windows) {
            0
        } else {
            let s = self.lock();
            s.arriving.values().map(|a| a.staging.layout.total.saturating_sub(a.moved.load(Relaxed))).sum()
        };
        let _ = std::fs::create_dir_all(&downloads);
        let free = fs4::available_space(&downloads).unwrap_or(u64::MAX).saturating_sub(spoken_for);
        let (staging, have) = match resumed {
            Some((staging, have)) => {
                let needed = (total - staging.layout.moved(&have)).saturating_add(files::SPARE);
                if !cfg!(windows) && free < needed {
                    return self.no_space(peer, &manifest, total, &mut tx, files::NoSpace { needed, free }).await;
                }
                (staging, have)
            }
            None => {
                let (d, w, m) = (downloads.clone(), who.clone(), manifest.clone());
                let documents = self.0.documents.clone();
                let made = tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(&d)?;
                    let made = Staging::create(&d, &w, &key, &m, !agreed, free)?;
                    // Android deletes files after a week if nobody told it about them, and a pause may last two.
                    if let Some(system) = documents {
                        system.publish(&[made.0.dir().to_path_buf()]);
                    }
                    anyhow::Ok(made)
                });
                match made.await? {
                    Ok((staging, have, gone)) => {
                        self.lock().jobs.retain(|j| j.kept.as_ref().is_none_or(|k| !gone.contains(k)));
                        (staging, have)
                    }
                    Err(e) => {
                        let e = match e.downcast::<files::NoSpace>() {
                            Ok(no) => return self.no_space(peer, &manifest, total, &mut tx, no).await,
                            Err(e) => e,
                        };
                        self.failed(peer, &manifest, total, why_not_saved(&e));
                        reply(&mut tx, Answer::CantSave).await?;
                        return Err(e);
                    }
                }
            }
        };

        let already = staging.layout.moved(&have);
        let count = wire::pieces(total);
        let left = (0..count).filter(|i| !has(&have, *i)).count() as u32;
        let moved = Arc::new(AtomicU64::new(already));
        let (events, mut done) = mpsc::unbounded_channel();
        let arriving = Arc::new(Arriving {
            staging,
            pieces: Mutex::new(Pieces { have: have.clone(), busy: HashSet::new(), left, touched: BTreeSet::new() }),
            moved: moved.clone(),
            events,
            over: watch::Sender::new(false),
            saving: Mutex::new(()),
            open: Mutex::default(),
        });
        let (stop, mut stopped) = watch::channel(false);
        let job = {
            let mut s = self.lock();
            if !s.saved.received {
                s.saved.received = true;
                self.save(&s);
            }
            s.arriving.insert((peer, key), arriving.clone());
            let id = s.next;
            s.next += 1;
            let kept = Some(arriving.staging.dir().to_path_buf());
            s.jobs.retain(|j| j.kept != kept && (j.peer != peer || j.view.sending || !finished(j.view.stage)));
            let mut job = new_job(id, peer, s.name_of(&peer), false, files::title(&manifest), Stage::Moving);
            job.kept = kept;
            job.view.size = total;
            job.moved = moved.clone();
            job.stop = Some(stop);
            job.running = true;
            s.jobs.push(job);
            id
        };
        self.touch();

        // Broken off, but worth keeping what arrived.
        let mut stalled = false;
        let mut silent = false;
        let mut saving: Option<tokio::task::JoinHandle<()>> = None;
        let result: Result<Option<(Vec<PathBuf>, usize)>> = async {
            // If the sender has just stopped, writing fails before their note about it is read. The note decides.
            let _ = wire::put(&mut tx, &Answer::Yes { have }).await;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let mut last_save = Instant::now();
            let mut progress = (moved.load(Relaxed), Instant::now());
            while arriving.pieces.lock().unwrap().left > 0 {
                tokio::select! {
                    event = done.recv() => event.context("stopped")??,
                    _ = tick.tick() => {
                        let now = moved.load(Relaxed);
                        let _ = wire::put(&mut tx, &Note::Progress(now)).await;
                        if now != progress.0 {
                            progress = (now, Instant::now());
                        } else if progress.1.elapsed() > STALLED {
                            stalled = true;
                            silent = true;
                            bail!("nothing has arrived for a while");
                        }
                        if last_save.elapsed() > Duration::from_secs(3) && saving.as_ref().is_none_or(|t| t.is_finished()) {
                            last_save = Instant::now();
                            saving = Some(arriving.clone().remember());
                        }
                    }
                    note = notes.recv() => match note {
                        Some(Note::Cancel) => return Ok(None),
                        Some(Note::Failed) => bail!("they couldn't finish sending it"),
                        Some(Note::Changed) => {
                            stalled = true;
                            bail!("some files changed")
                        }
                        _ => bail!("the other device stopped"),
                    },
                    _ = wanted(&mut stopped) => {
                        let _ = wire::put(&mut tx, &Note::Cancel).await;
                        return Ok(None);
                    }
                    _ = wanted(&mut replaced) => {
                        // They may have stopped this one first. Then their note about it is already on its way.
                        let note = tokio::time::timeout(Duration::from_millis(500), notes.recv()).await;
                        if matches!(note, Ok(Some(Note::Cancel))) {
                            return Ok(None);
                        }
                        bail!("they started over");
                    }
                }
            }
            // Everything is here. Noted first, so that giving it its names can be repeated if the app is closed now.
            if let Some(t) = saving.take() {
                let _ = t.await;
            }
            arriving.clone().remember().await?;
            let (a, d, documents) = (arriving.clone(), self.0.downloads.clone(), self.0.documents.clone());
            let saved = tokio::task::spawn_blocking(move || {
                a.open.lock().unwrap().clear();
                let saved = a.staging.finish(&d)?;
                if let Some(system) = documents {
                    system.publish(&saved.0);
                }
                anyhow::Ok(saved)
            })
            .await??;
            {
                let mut s = self.lock();
                s.saved.arrived.push(ticket);
                let extra = s.saved.arrived.len().saturating_sub(200);
                s.saved.arrived.drain(..extra);
                self.save(&s);
            }
            let _ = wire::put(&mut tx, &Note::Done).await;
            Ok(Some(saved))
        }
        .await;

        self.lock().arriving.remove(&(peer, key));
        // Pieces of this attempt that are still on their way must not write to files that are finished or handed on.
        arriving.over.send_replace(true);
        while !arriving.pieces.lock().unwrap().busy.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(t) = saving.take() {
            let _ = t.await;
        }
        arriving.open.lock().unwrap().clear();
        let lost = result.is_err() && (stalled || conn.close_reason().is_some() || *slot.2.borrow());
        // Stopped or removed at the same moment.
        let listed = self.lock().jobs.iter().any(|j| j.view.id == job);
        let lost = lost && listed;
        if result.is_err() && listed {
            // Whatever went wrong, what arrived is worth keeping. Only a person throws it away.
            if lost {
                self.lock().broke_off.insert(peer, Instant::now());
            }
            let _ = arriving.clone().remember().await;
        } else if !matches!(result, Ok(Some(_))) {
            let a = arriving.clone();
            tokio::task::spawn_blocking(move || a.staging.discard()).await?;
        }
        if silent {
            // For the sender this is then a lost connection, so it calls again and goes on by itself.
            conn.close(VarInt::from_u32(0), b"silent");
        }
        drop(slot);
        if let Err(e) = &result
            && !lost
        {
            tracing::debug!("couldn't receive: {e:#}");
            let _ = wire::put(&mut tx, &Note::Failed).await;
        }
        let _ = tx.finish();
        {
            let mut s = self.lock();
            match &result {
                Ok(None) => s.jobs.retain(|j| j.view.id != job),
                _ if lost => {
                    // Stays in sight, so it can be stopped while they are gone.
                    if let Some(j) = s.jobs.iter_mut().find(|j| j.view.id == job) {
                        let arrived = j.moved.load(Relaxed);
                        let (who, title, active) = (j.view.who.clone(), j.view.title.clone(), j.active);
                        *j = paused_job(job, peer, who, title, total, arrived, j.kept.take().unwrap_or_default());
                        j.active = active;
                        if !contact {
                            j.view.stage = Stage::Failed;
                            j.view.error = Some("The connection was lost. It carries on if they send it again.".into());
                        }
                    }
                }
                _ => {
                    if let Some(j) = s.jobs.iter_mut().find(|j| j.view.id == job) {
                        j.running = false;
                        j.stop = None;
                        j.kept = None;
                        match &result {
                            Ok(Some(saved)) => {
                                j.view.stage = Stage::Done;
                                (j.view.saved, j.view.skipped) = saved.clone();
                            }
                            Err(e) => {
                                j.view.stage = Stage::Failed;
                                j.view.error = Some(plain(e));
                            }
                            Ok(None) => {}
                        }
                        let ended = finished(j.view.stage).then(|| j.view.clone());
                        if let Some(job) = ended {
                            s.log(job);
                        }
                    }
                }
            }
        }
        self.touch();
        let _ = tokio::time::timeout(Duration::from_secs(5), tx.stopped()).await;
        result.map(|_| ())
    }

    async fn no_space(&self, peer: EndpointId, manifest: &Manifest, size: u64, tx: &mut SendStream, no: files::NoSpace) -> Result<()> {
        let why = format!("There isn't enough space. This needs {}, and {} is free.", size_text(no.needed), size_text(no.free));
        self.failed(peer, manifest, size, why);
        reply(tx, Answer::NoSpace { free: no.free }).await
    }

    /// Shows a transfer that could not even begin.
    fn failed(&self, peer: EndpointId, manifest: &Manifest, size: u64, why: String) {
        let mut s = self.lock();
        let id = s.next;
        s.next += 1;
        let mut job = new_job(id, peer, s.name_of(&peer), false, files::title(manifest), Stage::Failed);
        job.view.size = size;
        job.view.error = Some(why);
        s.jobs.push(job);
        drop(s);
        self.touch();
    }

    /// A device sends one thing at a time. A new offer from it means that whatever it did before has ended, even
    /// if this side has not noticed yet. That attempt puts its progress away first, then this one takes over.
    async fn take_slot(&self, which: (EndpointId, Key)) -> Result<(Slot, watch::Receiver<bool>)> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            {
                let mut s = self.lock();
                let mut free = true;
                for (_, old) in s.slots.iter().filter(|((peer, _), _)| *peer == which.0) {
                    old.send_replace(true);
                    free = false;
                }
                if free {
                    let (tx, rx) = watch::channel(false);
                    s.slots.insert(which, tx);
                    return Ok((Slot(self.clone(), which, rx.clone()), rx));
                }
            }
            if Instant::now() > deadline {
                bail!("the transfer before this one is still busy");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Asks the person, unless they already chose to always accept.
    async fn ask(&self, peer: EndpointId, manifest: &Manifest, size: u64, notes: &mut mpsc::Receiver<Note>, replaced: &mut watch::Receiver<bool>) -> Result<bool> {
        let (reply, answered) = oneshot::channel();
        let id = {
            let mut s = self.lock();
            let contact = s.saved.contacts.iter().find(|c| c.id == peer && !c.unconfirmed);
            if contact.is_some_and(|c| c.trusted) {
                return Ok(true);
            }
            let known = contact.is_some();
            let turned_down = s.declined.get(&peer).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
            let quiet = s.quiet_until.get(&known.then_some(peer)).is_some_and(|t| Instant::now() < *t);
            if quiet || (!known && turned_down) {
                return Ok(false);
            }
            let strangers = s.offers.iter().filter(|o| !o.view.contact).count();
            if s.offers.iter().any(|o| o.view.peer == peer.to_string()) || (!known && strangers >= 5) {
                bail!("there is already a question open");
            }
            let name = s.name_of(&peer);
            let id = s.next;
            s.next += 1;
            s.offers.push(Offer {
                view: OfferView { id, peer: peer.to_string(), name, contact: known, title: files::title(manifest), files: manifest.files.len(), size },
                reply,
            });
            id
        };
        self.touch();
        let answer = tokio::select! {
            a = answered => a.ok(),
            // The sender changed their mind or went away.
            _ = notes.recv() => None,
            _ = wanted(replaced) => None,
        };
        {
            let mut s = self.lock();
            let known = s.knows(&peer);
            s.offers.retain(|o| o.view.id != id);
            // Asking and taking it back over and over would keep the window covered. A few in a minute are enough.
            if !answer.is_some_and(|(yes, _)| yes) {
                let from = known.then_some(peer);
                let times = s.bother.entry(from).or_default();
                times.retain(|t| t.elapsed() < Duration::from_secs(60));
                times.push(Instant::now());
                if times.len() >= if known { 6 } else { 3 } {
                    s.quiet_until.insert(from, Instant::now() + Duration::from_secs(180));
                }
            }
        }
        self.touch();
        let Some((yes, always)) = answer else { bail!("withdrawn") };
        if yes && always {
            self.befriend(peer);
            self.set_trusted(&peer.to_string(), true);
        }
        Ok(yes)
    }

    async fn take_piece(&self, peer: EndpointId, mut rx: RecvStream) {
        let Ok(head) = wire::get::<PieceHead>(&mut rx, SMALL).await else { return };
        let Some(arriving) = self.lock().arriving.get(&(peer, head.key)).cloned() else {
            let _ = rx.stop(VarInt::from_u32(0));
            return;
        };
        {
            let mut p = arriving.pieces.lock().unwrap();
            if *arriving.over.borrow() {
                return;
            }
            if head.index >= wire::pieces(arriving.staging.layout.total) || has(&p.have, head.index) || !p.busy.insert(head.index) {
                let _ = rx.stop(VarInt::from_u32(0));
                return;
            }
        }
        let mut counted = 0;
        let result = arriving.write_piece(head.index, &mut rx, &mut counted).await;
        let mut p = arriving.pieces.lock().unwrap();
        p.busy.remove(&head.index);
        match result {
            Ok(()) => {
                p.have[head.index as usize / 8] |= 1 << (head.index % 8);
                p.left -= 1;
                p.touched.extend(arriving.staging.layout.spans(head.index).iter().map(|s| s.file));
                let _ = arriving.events.send(Ok(()));
            }
            Err(e) => {
                arriving.moved.fetch_sub(counted, Relaxed);
                // A broken stream just means the connection went. A disk error ends the transfer.
                if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.raw_os_error().is_some()) {
                    let _ = arriving.events.send(Err(e.context("couldn't save the file")));
                }
            }
        }
    }
}

impl Arriving {
    fn file(&self, i: usize) -> std::io::Result<Arc<std::fs::File>> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = open.get(&i) {
            return Ok(f.clone());
        }
        // A folder can hold more files than a program may have open.
        if open.len() >= 64 {
            open.clear();
        }
        let f = Arc::new(self.staging.open(i)?);
        open.insert(i, f.clone());
        Ok(f)
    }

    async fn write_piece(&self, index: u32, rx: &mut RecvStream, counted: &mut u64) -> Result<()> {
        let mut over = self.over.subscribe();
        for span in self.staging.layout.spans(index) {
            let file = self.file(span.file)?;
            let mut at = span.offset;
            let end = span.offset + span.len;
            while at < end {
                let want = (end - at).min(BLOCK as u64) as usize;
                let mut block = BytesMut::with_capacity(want);
                while block.len() < want {
                    let part = tokio::select! {
                        part = rx.read_chunk(want - block.len()) => part?.context("cut short")?,
                        _ = wanted(&mut over) => bail!("too late"),
                    };
                    self.moved.fetch_add(part.len() as u64, Relaxed);
                    *counted += part.len() as u64;
                    block.extend_from_slice(&part);
                }
                let f = file.clone();
                tokio::task::spawn_blocking(move || files::write_at(&f, &block, at)).await??;
                at += want as u64;
            }
        }
        tokio::select! {
            more = rx.read_chunk(1) => if more?.is_some() { bail!("too long") },
            _ = wanted(&mut over) => bail!("too late"),
        }
        Ok(())
    }

    fn remember(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::task::spawn_blocking(move || {
            let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
            let (have, touched) = {
                let mut p = self.pieces.lock().unwrap();
                (p.have.clone(), std::mem::take(&mut p.touched))
            };
            // A piece only counts once its bytes really are on the disk.
            let synced = touched.iter().try_for_each(|i| self.file(*i)?.sync_data());
            if let Err(e) = synced.map_err(anyhow::Error::from).and_then(|()| self.staging.save(&have)) {
                tracing::warn!("couldn't note progress: {e:#}");
                self.pieces.lock().unwrap().touched.extend(touched);
            }
        })
    }
}

struct Outgoing {
    conn: Connection,
    key: Key,
    manifest: Manifest,
    sources: Vec<Source>,
    documents: Option<Arc<dyn Documents>>,
    layout: Layout,
    todo: Vec<u32>,
    next: AtomicU64,
}

impl Outgoing {
    async fn lane(self: Arc<Self>) -> Result<()> {
        while let Some(&index) = self.todo.get(self.next.fetch_add(1, Relaxed) as usize) {
            let mut tx = self.conn.open_uni().await?;
            // Finish older pieces first, so an interruption leaves whole pieces rather than many halves.
            tx.set_incremental(false)?;
            if let Err(e) = self.piece(index, &mut tx).await {
                // Dropping the stream would end it like a finished one.
                let _ = tx.reset(VarInt::from_u32(0));
                return Err(e);
            }
            tx.finish()?;
        }
        Ok(())
    }

    async fn piece(self: &Arc<Self>, index: u32, tx: &mut SendStream) -> Result<()> {
        {
            wire::put(tx, &PieceHead { key: self.key, index }).await?;
            for span in self.layout.spans(index) {
                let mut at = span.offset;
                let end = span.offset + span.len;
                let mut file = None;
                while at < end {
                    let me = self.clone();
                    let want = (end - at).min(BLOCK as u64) as usize;
                    let (f, block) = tokio::task::spawn_blocking(move || {
                        let (source, meta) = (&me.sources[span.file], &me.manifest.files[span.file]);
                        let f = match file {
                            Some(f) => f,
                            None => files::open_source(source, meta, me.documents.as_deref())?,
                        };
                        let mut block = vec![0; want];
                        if let Err(e) = files::read_at(&f, &mut block, at) {
                            files::unchanged(&f, meta, source)?;
                            return Err(files::unreadable(e, &meta.path));
                        }
                        // Looked at again before the last bytes go out, so a piece is never half old and half new.
                        if at + want as u64 == end {
                            files::unchanged(&f, meta, source)?;
                        }
                        anyhow::Ok((f, block))
                    })
                    .await??;
                    file = Some(f);
                    tx.write_chunk(Bytes::from(block)).await?;
                    at += want as u64;
                }
            }
        }
        Ok(())
    }
}

/// Reads notes in a task of its own, so that a half-read one is never lost while something else happens.
fn listen(mut rx: RecvStream) -> mpsc::Receiver<Note> {
    let (tx, notes) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Ok(note) = wire::get::<Note>(&mut rx, SMALL).await {
            if tx.send(note).await.is_err() {
                break;
            }
        }
    });
    notes
}

/// Resolves when the person presses stop, or the job is taken off the list.
async fn wanted(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

fn new_job(id: u64, peer: EndpointId, who: String, sending: bool, title: String, stage: Stage) -> Job {
    Job {
        view: JobView {
            id,
            peer: peer.to_string(),
            who,
            sending,
            title,
            stage,
            size: 0,
            moved: 0,
            rate: 0,
            error: None,
            saved: vec![],
            skipped: 0,
            by: None,
        },
        peer,
        moved: Arc::default(),
        clock: None,
        stop: None,
        running: false,
        kept: None,
        active: None,
    }
}

fn paused_job(id: u64, peer: EndpointId, who: String, title: String, size: u64, moved: u64, kept: PathBuf) -> Job {
    let mut job = new_job(id, peer, who, false, title, Stage::Waiting);
    job.view.size = size;
    job.moved = Arc::new(AtomicU64::new(moved));
    job.kept = Some(kept);
    job
}

fn tally<K: std::hash::Hash + Eq + Clone>(counts: &mut HashMap<K, usize>, key: &K, by: isize) -> usize {
    let n = counts.entry(key.clone()).or_default();
    *n = n.saturating_add_signed(by);
    let now = *n;
    if now == 0 {
        counts.remove(key);
    }
    now
}

/// Names that a person would read as the same.
fn look_alike(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn finished(stage: Stage) -> bool {
    matches!(stage, Stage::Done | Stage::Declined | Stage::Failed)
}

fn title_of(items: &[Item]) -> String {
    match items {
        [Item::Path(one)] => one.file_name().map_or_else(|| "Files".into(), |n| n.to_string_lossy().into_owned()),
        [Item::Document { name, .. }] => name.clone(),
        many => format!("{} items", many.len()),
    }
}

async fn reply(tx: &mut SendStream, answer: Answer) -> Result<()> {
    wire::put(tx, &answer).await?;
    tx.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), tx.stopped()).await;
    Ok(())
}

fn why_not_saved(e: &anyhow::Error) -> String {
    let denied = e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    if denied && cfg!(target_os = "macos") {
        "Toss isn't allowed to use your Downloads folder. Turn it on in System Settings, Privacy & Security, Files & Folders.".into()
    } else {
        format!("Couldn't save to Downloads. {}", sentence(e))
    }
}

/// Network errors speak of streams and codes. To a person they all mean the same.
fn plain(e: &anyhow::Error) -> String {
    use iroh::endpoint::{ConnectionError, ReadError, ReadExactError, WriteError};
    if e.is::<WriteError>() || e.is::<ReadError>() || e.is::<ReadExactError>() || e.is::<ConnectionError>() {
        "The other device stopped.".into()
    } else {
        sentence(e)
    }
}

/// "they only have 2 GB free" becomes "They only have 2 GB free."
fn sentence(e: &anyhow::Error) -> String {
    let text = e.to_string();
    let mut chars = text.chars();
    let mut out: String = chars.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
    out.push_str(chars.as_str());
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

fn size_text(bytes: u64) -> String {
    if bytes >= 1_000_000_000 { format!("{:.1} GB", bytes as f64 / 1e9) } else { format!("{} MB", bytes / 1_000_000) }
}

fn platform() -> String {
    std::env::consts::OS.into()
}

fn relayed(conn: &Connection) -> bool {
    conn.paths().iter().any(|p| p.is_selected() && p.is_relay())
}
