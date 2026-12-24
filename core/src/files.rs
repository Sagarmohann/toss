//! Reading what is sent, and safely storing what arrives.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::wire::{FileMeta, Key, MAX_ENTRIES, Manifest, PIECE, pieces};

/// One stretch of a file inside a piece.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub file: usize,
    pub offset: u64,
    pub len: u64,
}

/// Finds which files each piece covers.
#[derive(Debug, Clone)]
pub struct Layout {
    starts: Vec<u64>,
    sizes: Vec<u64>,
    pub total: u64,
}

impl Layout {
    pub fn new(manifest: &Manifest) -> Result<Self> {
        let total = manifest.total()?;
        let mut at = 0;
        let mut starts = Vec::with_capacity(manifest.files.len());
        for f in &manifest.files {
            starts.push(at);
            at += f.size;
        }
        let sizes = manifest.files.iter().map(|f| f.size).collect();
        Ok(Self { starts, sizes, total })
    }

    /// How many bytes the finished pieces hold.
    pub fn moved(&self, have: &[u8]) -> u64 {
        (0..pieces(self.total)).filter(|i| has(have, *i)).map(|i| self.piece_len(i)).sum()
    }

    pub fn piece_len(&self, index: u32) -> u64 {
        let start = index as u64 * PIECE;
        self.total.saturating_sub(start).min(PIECE)
    }

    pub fn spans(&self, index: u32) -> Vec<Span> {
        let mut at = index as u64 * PIECE;
        let end = at + self.piece_len(index);
        let mut file = self.starts.partition_point(|s| *s <= at).saturating_sub(1);
        let mut out = Vec::new();
        while at < end {
            let offset = at - self.starts[file];
            let len = (self.sizes[file] - offset).min(end - at);
            if len > 0 {
                out.push(Span { file, offset, len });
            }
            at += len;
            file += 1;
        }
        out
    }
}

fn modified(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64)
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}
#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}

/// Room to leave on the disk.
pub const SPARE: u64 = 200 << 20;

#[derive(Debug)]
pub struct NoSpace {
    pub needed: u64,
    pub free: u64,
}

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("there isn't enough space")
    }
}

impl std::error::Error for NoSpace {}

/// A file is no longer what was offered.
#[derive(Debug)]
pub struct Changed(pub String);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "“{}” keeps changing. Close the app that is saving it, then send it again", self.0)
    }
}

impl std::error::Error for Changed {}

/// Something a person chose to send.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)] // A path stays plain text, as it was before phones.
pub enum Item {
    Path(PathBuf),
    /// On a phone, a file or folder that only the system can open. `name` is what the person sees.
    Document { uri: String, name: String },
}

/// One thing under a document. The document itself has an empty path.
#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    pub path: String,
    #[serde(default)]
    pub uri: String,
    #[serde(default)]
    pub size: u64,
    /// Nanoseconds since 1970, or 0 if the system doesn't know.
    #[serde(default)]
    pub modified: i64,
    #[serde(default)]
    pub folder: bool,
}

/// What the system has to do on a phone. Computers have no need for it.
pub trait Documents: Send + Sync {
    fn list(&self, uri: &str) -> io::Result<Vec<Entry>>;
    fn open(&self, uri: &str) -> io::Result<File>;
    /// Files written by path are unknown to other apps until the system is told about them.
    fn publish(&self, paths: &[PathBuf]);
}

/// Where a file of the list is on this device.
#[derive(Debug)]
pub enum Source {
    Path(PathBuf),
    /// A phone's list and the file itself often disagree about the time of the last change, so what counts is
    /// the time the file had when it was first opened.
    Document(String, OnceLock<i64>),
}

pub struct Scan {
    pub manifest: Manifest,
    pub sources: Vec<Source>,
    /// Links that were left out.
    pub skipped: usize,
}

/// Lists everything under what was chosen.
pub fn scan(items: &[Item], documents: Option<&dyn Documents>) -> Result<Scan> {
    let mut manifest = Manifest::default();
    let mut sources = Vec::new();
    let mut skipped = 0;
    let mut tops = HashSet::new();
    for item in items {
        let name = match item {
            Item::Path(root) => root.file_name().context("choose a file or a folder, not a whole disk")?.to_string_lossy().into_owned(),
            Item::Document { name, .. } => name.replace('/', "_"),
        };
        let mut top = name.clone();
        let mut n = 2;
        while !tops.insert(top.to_lowercase()) {
            top = numbered(&name, n);
            n += 1;
        }
        let root = match item {
            Item::Path(root) => root,
            Item::Document { uri, .. } => {
                let documents = documents.context("this can only be sent from the phone it is on")?;
                let mut entries = documents.list(uri).map_err(|e| unreadable(e, &top))?;
                // The same folder has to give the same list every time, or a transfer can't go on after a break.
                entries.sort_by(|a, b| a.path.cmp(&b.path));
                if manifest.files.len() + manifest.folders.len() + entries.len() > MAX_ENTRIES {
                    bail!("there are too many files to send at once; zip the folder first");
                }
                for e in entries {
                    let path = if e.path.is_empty() { top.clone() } else { format!("{top}/{}", e.path) };
                    if e.folder {
                        manifest.folders.push(path);
                    } else {
                        manifest.files.push(FileMeta { path, size: e.size, modified: e.modified, executable: false });
                        sources.push(Source::Document(e.uri, OnceLock::new()));
                    }
                }
                continue;
            }
        };
        for entry in WalkDir::new(root).follow_root_links(true).sort_by_file_name() {
            let entry = entry.map_err(|e| {
                let place = e.path().unwrap_or(root).display().to_string();
                anyhow::anyhow!("couldn't read {place}")
            })?;
            // Notes the system keeps for itself, not something a person means to send.
            let name = entry.file_name().to_string_lossy();
            if entry.depth() > 0 && [".DS_Store", "desktop.ini", "Thumbs.db"].iter().any(|n| name.eq_ignore_ascii_case(n)) {
                continue;
            }
            let inside = entry.path().strip_prefix(root)?;
            let mut path = top.clone();
            for part in inside.components() {
                path.push('/');
                path.push_str(&part.as_os_str().to_string_lossy());
            }
            // Links inside a folder are left out, so nothing outside it is sent by surprise.
            let meta = if entry.depth() == 0 { fs::metadata(entry.path())? } else { fs::symlink_metadata(entry.path())? };
            if meta.is_dir() {
                manifest.folders.push(path);
            } else if meta.is_file() {
                manifest.files.push(FileMeta {
                    path,
                    size: meta.len(),
                    modified: modified(&meta),
                    executable: is_executable(&meta),
                });
                sources.push(Source::Path(entry.path().to_path_buf()));
            } else if meta.is_symlink() {
                skipped += 1;
            }
            if manifest.files.len() + manifest.folders.len() > MAX_ENTRIES {
                bail!("there are too many files to send at once; zip the folder first");
            }
        }
    }
    if manifest.files.is_empty() && manifest.folders.is_empty() {
        bail!("there is nothing to send");
    }
    Ok(Scan { manifest, sources, skipped })
}

/// Opens a file for sending and makes sure it is still the one that was offered.
pub fn open_source(source: &Source, meta: &FileMeta, documents: Option<&dyn Documents>) -> Result<File> {
    let opened = match source {
        Source::Path(path) => File::open(path),
        Source::Document(uri, _) => documents.ok_or(io::ErrorKind::Unsupported.into()).and_then(|d| d.open(uri)),
    };
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(Changed(short(&meta.path))),
        Err(e) => return Err(unreadable(e, &meta.path)),
    };
    unchanged(&file, meta, source)?;
    Ok(file)
}

/// Says in plain words why a file can't be read.
pub fn unreadable(e: io::Error, path: &str) -> anyhow::Error {
    let name = short(path);
    if is_in_use(&e) {
        anyhow::anyhow!("“{name}” is open in another program. Close it there, then send again")
    } else if cfg!(target_os = "android") && e.kind() == io::ErrorKind::PermissionDenied {
        anyhow::anyhow!("“{name}” can't be read any more. Share or choose it again")
    } else if cfg!(target_os = "android") && e.kind() == io::ErrorKind::NotSeekable {
        anyhow::anyhow!("“{name}” is only in the cloud. Save it to the phone first, then send it")
    } else {
        anyhow::Error::new(e).context(format!("couldn't read “{name}”"))
    }
}

/// Windows refuses to touch files that another program holds open.
fn is_in_use(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33))
}

/// Virus scanners on Windows hold every new file for a moment, and a file that is held can't be renamed.
fn patiently<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let give_up = Instant::now() + Duration::from_secs(30);
    loop {
        match f() {
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) && Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

pub fn unchanged(file: &File, meta: &FileMeta, source: &Source) -> Result<()> {
    let now = file.metadata()?;
    let when = modified(&now);
    let offered = match source {
        Source::Path(_) => meta.modified,
        Source::Document(_, first) => *first.get_or_init(|| when),
    };
    if now.len() != meta.size || when != offered {
        bail!(Changed(short(&meta.path)));
    }
    Ok(())
}

pub fn short(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

#[cfg(unix)]
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}
#[cfg(unix)]
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}
#[cfg(windows)]
pub fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}
#[cfg(windows)]
pub fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Turns a name from another device into one that is safe here. `None` if it cannot be used at all.
fn safe_name(name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." || name.len() > 1024 {
        return None;
    }
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' => '_',
            c if c.is_control() || is_hidden_mark(c) => '_',
            // The shared storage of a phone refuses the same ones as Windows.
            '<' | '>' | ':' | '"' | '|' | '?' | '*' if cfg!(any(windows, target_os = "android")) => '_',
            c => c,
        })
        .collect();
    if cfg!(windows) {
        let trimmed = out.trim_end_matches(['.', ' ']).len();
        out.truncate(trimmed);
        let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit());
        if device {
            out.insert(0, '_');
        }
    }
    if out.len() > 240 {
        // Keep the ending, or the file no longer opens with the right program.
        let end = out.rfind('.').filter(|i| *i > 0 && out.len() - i <= 16).map(|i| out.split_off(i)).unwrap_or_default();
        while out.len() + end.len() > 240 {
            out.pop();
        }
        out.push_str(&end);
    }
    Some(if out.is_empty() { "_".into() } else { out })
}

/// Marks that can make "photo-gpj.exe" look like "photo-exe.jpg", or carry text that only a machine reads.
/// The joiners 200c and 200d stay, because Hindi, Persian and many emoji need them.
pub fn is_hidden_mark(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180e}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0d}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

fn safe_path(path: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    let mut depth = 0;
    for part in path.split('/') {
        match safe_name(part) {
            Some(p) => out.push(p),
            None => bail!("unsafe file name"),
        }
        depth += 1;
    }
    if depth > 64 {
        bail!("folders are nested too deeply");
    }
    Ok(out)
}

/// Checks a list from another device before anything is shown or written.
pub fn check(manifest: &Manifest) -> Result<u64> {
    if manifest.files.len() + manifest.folders.len() > MAX_ENTRIES {
        bail!("too many files");
    }
    if manifest.files.is_empty() && manifest.folders.is_empty() {
        bail!("nothing in it");
    }
    for p in manifest.files.iter().map(|f| &f.path).chain(&manifest.folders) {
        safe_path(p)?;
    }
    manifest.total()
}

/// What to call a transfer, worked out from what is really in it.
pub fn title(manifest: &Manifest) -> String {
    let tops: HashSet<&str> =
        manifest.files.iter().map(|f| &f.path).chain(&manifest.folders).filter_map(|p| p.split('/').next()).collect();
    match tops.iter().next() {
        Some(one) if tops.len() == 1 => safe_name(one).unwrap_or_default(),
        _ => format!("{} items", tops.len()),
    }
}

fn numbered(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 8 && !ext.contains(' ') => format!("{stem} {n}.{ext}"),
        _ => format!("{name} {n}"),
    }
}

fn free_name(folder: &Path, name: &str) -> PathBuf {
    let mut path = folder.join(name);
    let mut n = 2;
    while path.symlink_metadata().is_ok() {
        path = folder.join(numbered(name, n));
        n += 1;
    }
    path
}

#[derive(Serialize, Deserialize)]
struct Saved {
    peer: String,
    manifest: Manifest,
    have: Vec<u8>,
    /// The size the person said yes to. Stays the same however often the files change afterwards.
    agreed: u64,
}

/// A transfer that is arriving. Files are kept under plain numbers in a private folder and get their
/// real names only once everything is here, so a half-finished or hostile transfer never touches
/// anything else in Downloads.
#[derive(Debug)]
pub struct Staging {
    dir: PathBuf,
    peer: String,
    agreed: u64,
    pub manifest: Manifest,
    pub layout: Layout,
}

const DAY: Duration = Duration::from_secs(86400);
const KEEP: Duration = Duration::from_secs(14 * 86400);

fn age(path: &Path) -> Option<Duration> {
    // A clock that was set back makes files look newer than now. That is no reason to call them old.
    Some(fs::metadata(path).and_then(|m| m.modified()).ok()?.elapsed().unwrap_or(Duration::ZERO))
}

fn has(bits: &[u8], i: u32) -> bool {
    bits.get(i as usize / 8).is_some_and(|b| b >> (i % 8) & 1 == 1)
}

fn read_saved(dir: &Path) -> Option<(Saved, Layout)> {
    let saved: Saved = postcard::from_bytes(&fs::read(dir.join("state")).ok()?).ok()?;
    let layout = Layout::new(&saved.manifest).ok()?;
    (saved.have.len() == (pieces(layout.total) as usize).div_ceil(8)).then_some((saved, layout))
}

/// A transfer that stopped halfway, found on the disk.
pub struct Paused {
    pub dir: PathBuf,
    pub peer: String,
    pub title: String,
    pub size: u64,
    pub moved: u64,
    pub age: Duration,
}

/// Lists what is half finished, and clears away what nobody finished within two weeks.
pub fn paused(downloads: &Path) -> Vec<Paused> {
    let mut out = Vec::new();
    let Ok(all) = fs::read_dir(downloads.join(".toss")) else { return out };
    for entry in all.flatten() {
        let dir = entry.path();
        let old = age(&dir.join("state"));
        match (read_saved(&dir), old) {
            (Some((s, layout)), Some(age)) if age < KEEP => {
                let moved = layout.moved(&s.have);
                out.push(Paused { dir, peer: s.peer, title: title(&s.manifest), size: layout.total, moved, age });
            }
            // Without a readable note it may be one that is only just being set up.
            (None, _) if age(&dir).is_none_or(|a| a < DAY) => {}
            _ => drop(fs::remove_dir_all(dir)),
        }
    }
    out
}

/// Deletes everything half finished from one device.
pub fn forget(downloads: &Path, peer: &str) {
    let Ok(all) = fs::read_dir(downloads.join(".toss")) else { return };
    for dir in all.flatten().map(|e| e.path()) {
        if read_saved(&dir).is_some_and(|(s, _)| s.peer == peer) {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// What an earlier, interrupted version of a transfer can still give to a newer one.
struct Reuse {
    dir: PathBuf,
    /// For each file of the new list, the same file in the old one.
    files: Vec<Option<usize>>,
    have: Vec<u8>,
    gained: u64,
    title: String,
    agreed: u64,
}

/// A folder that is being worked on changes between two attempts. The files in it that did not change
/// need not travel again.
fn reusable(downloads: &Path, peer: &str, manifest: &Manifest, layout: &Layout) -> Option<Reuse> {
    let all = fs::read_dir(downloads.join(".toss")).ok()?;
    let mut best: Option<Reuse> = None;
    for dir in all.flatten().map(|e| e.path()) {
        let Some((old, was)) = read_saved(&dir) else { continue };
        if old.peer != peer || age(&dir.join("state")).is_none_or(|a| a > KEEP) {
            continue;
        }
        let index: HashMap<&str, usize> = old.manifest.files.iter().enumerate().map(|(i, f)| (f.path.as_str(), i)).collect();
        let intact = |i: usize| fs::metadata(dir.join(i.to_string())).is_ok_and(|m| m.len() == old.manifest.files[i].size);
        let files: Vec<_> = manifest
            .files
            .iter()
            .map(|f| index.get(f.path.as_str()).copied().filter(|&i| old.manifest.files[i] == *f && intact(i)))
            .collect();
        let mut have = vec![0; (pieces(layout.total) as usize).div_ceil(8)];
        let mut gained = 0;
        for i in 0..pieces(layout.total) {
            let here = layout.spans(i).iter().all(|s| {
                files[s.file].is_some_and(|f| {
                    let from = was.starts[f] + s.offset;
                    (from / PIECE..=(from + s.len - 1) / PIECE).all(|p| has(&old.have, p as u32))
                })
            });
            if here {
                have[i as usize / 8] |= 1 << (i % 8);
                gained += layout.piece_len(i);
            }
        }
        if gained > 0 && best.as_ref().is_none_or(|b| gained > b.gained) {
            best = Some(Reuse { dir, files, have, gained, title: title(&old.manifest), agreed: old.agreed });
        }
    }
    best
}

fn older_versions(downloads: &Path, peer: &str, name: &str, not: &Path) -> Vec<PathBuf> {
    let Ok(all) = fs::read_dir(downloads.join(".toss")) else { return vec![] };
    let same = |dir: &PathBuf| dir != not && read_saved(dir).is_some_and(|(s, _)| s.peer == peer && title(&s.manifest) == name);
    all.flatten().map(|e| e.path()).filter(same).collect()
}

/// Whether this is what the person already agreed to, give or take the files that changed since.
pub fn continues(downloads: &Path, peer: &str, manifest: &Manifest) -> bool {
    let Ok(layout) = Layout::new(manifest) else { return false };
    reusable(downloads, peer, manifest, &layout)
        .is_some_and(|r| r.title == title(manifest) && layout.total <= r.agreed.saturating_add(r.agreed / 10 + (100 << 20)))
}

pub fn staging_dir(downloads: &Path, peer: &str, key: &Key) -> PathBuf {
    let mut h = blake3::Hasher::new();
    h.update(peer.as_bytes());
    h.update(key);
    downloads.join(".toss").join(&h.finalize().to_hex()[..32])
}

/// How much of the disk is really in use there. Files that wait for their pieces are full of holes on a Mac.
fn held_by(dir: &Path) -> u64 {
    let used = |m: fs::Metadata| {
        #[cfg(unix)]
        return std::os::unix::fs::MetadataExt::blocks(&m) * 512;
        #[cfg(not(unix))]
        m.len()
    };
    fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(used).sum()
}

impl Staging {
    /// Picks up a transfer that was accepted before. Returns it with the pieces already here.
    pub fn resume(downloads: &Path, peer: &str, key: &Key, manifest: &Manifest) -> Option<(Self, Vec<u8>)> {
        let dir = staging_dir(downloads, peer, key);
        if age(&dir.join("state")).is_none_or(|a| a > KEEP) {
            return None;
        }
        let (saved, layout) = read_saved(&dir)?;
        (saved.peer == peer && saved.manifest == *manifest).then(|| (Self { dir, peer: peer.into(), agreed: saved.agreed, manifest: manifest.clone(), layout }, saved.have))
    }

    /// Prepares a new transfer. Takes over what an earlier version of it left, and names the folders that are gone
    /// because of it. `asked` tells whether the person has just said yes to exactly this.
    pub fn create(
        downloads: &Path,
        peer: &str,
        key: &Key,
        manifest: &Manifest,
        asked: bool,
        free: u64,
    ) -> Result<(Self, Vec<u8>, Vec<PathBuf>)> {
        let layout = Layout::new(manifest)?;
        let dir = staging_dir(downloads, peer, key);
        let _ = fs::remove_dir_all(&dir);
        private_folder(&downloads.join(".toss"))?;
        let old = reusable(downloads, peer, manifest, &layout);
        let mut gone = older_versions(downloads, peer, &title(manifest), &dir);
        gone.retain(|d| old.as_ref().is_none_or(|o| o.dir != *d));
        // What earlier attempts hold is used again or given back, so it counts as free. Looked at first, because
        // Windows sets the room aside as soon as the files get their size.
        let held: u64 = gone.iter().chain(old.iter().map(|o| &o.dir)).map(|d| held_by(d)).sum();
        let (free, needed) = (free.saturating_add(held), layout.total.saturating_add(SPARE));
        if free < needed {
            bail!(NoSpace { needed, free });
        }
        fs::create_dir(&dir)?;
        for old in &gone {
            let _ = fs::remove_dir_all(old);
        }
        let mut have = vec![0; (pieces(layout.total) as usize).div_ceil(8)];
        let mut agreed = layout.total;
        let mut fresh: Vec<usize> = (0..manifest.files.len()).collect();
        if let Some(old) = old {
            // From here on its files move away, so its own note is no longer true.
            fs::remove_file(old.dir.join("state"))?;
            for (i, from) in old.files.iter().enumerate().filter_map(|(i, f)| Some((i, (*f)?))) {
                patiently(|| fs::rename(old.dir.join(from.to_string()), dir.join(i.to_string())))?;
            }
            fresh.retain(|i| old.files[*i].is_none());
            let _ = fs::remove_dir_all(&old.dir);
            if !asked {
                agreed = old.agreed;
            }
            have = old.have;
            gone.push(old.dir);
        }
        for i in fresh {
            if let Err(e) = File::create(dir.join(i.to_string())).and_then(|new| new.set_len(manifest.files[i].size)) {
                let _ = fs::remove_dir_all(&dir);
                return Err(e.into());
            }
        }
        let me = Self { dir, peer: peer.into(), agreed, manifest: manifest.clone(), layout };
        me.save(&have)?;
        Ok((me, have, gone))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn open(&self, file: usize) -> io::Result<File> {
        patiently(|| OpenOptions::new().write(true).open(self.dir.join(file.to_string())))
    }

    /// Records finished pieces. Their bytes have to be on the disk already.
    pub fn save(&self, have: &[u8]) -> Result<()> {
        let saved =
            Saved { peer: self.peer.clone(), manifest: self.manifest.clone(), have: have.to_vec(), agreed: self.agreed };
        write_private(&self.dir.join("state"), &postcard::to_stdvec(&saved)?)
    }

    pub fn discard(&self) {
        // Without its note, whatever can't be deleted right now is at least never taken for a paused transfer.
        let _ = fs::remove_file(self.dir.join("state"));
        let _ = fs::remove_dir_all(&self.dir);
    }

    /// Gives everything its real name and moves it to Downloads. Returns what to show in the file manager.
    /// Can be repeated if the app was closed in the middle of it. The number says how many files the system's
    /// virus protection took away.
    pub fn finish(&self, downloads: &Path) -> Result<(Vec<PathBuf>, usize)> {
        let out = self.dir.join("out");
        let placed = self.dir.join("placed");
        let mut blocked = 0;
        if !placed.exists() {
            blocked = self.place(&out)?;
            File::create(&placed)?;
        }
        // Two transfers that end together must not pick the same free name.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let mut done = Vec::new();
        let mut tops: Vec<_> = fs::read_dir(&out)?.collect::<io::Result<_>>()?;
        tops.sort_by_key(|e| e.file_name());
        for top in tops {
            let name = top.file_name().to_string_lossy().into_owned();
            let mut to = free_name(downloads, &name);
            let mut n = 2;
            while let Err(e) = patiently(|| fs::rename(top.path(), &to)) {
                // A phone doesn't show the files of other apps, but won't let us take their names either.
                if !cfg!(target_os = "android") || n > 100 {
                    return Err(e.into());
                }
                to = downloads.join(numbered(&name, n));
                n += 1;
            }
            done.push(to);
        }
        self.discard();
        Ok((done, blocked))
    }

    fn place(&self, out: &Path) -> Result<usize> {
        let mut blocked = 0;
        fs::create_dir_all(out)?;
        for f in &self.manifest.folders {
            fs::create_dir_all(out.join(safe_path(f)?))?;
        }
        for (i, f) in self.manifest.files.iter().enumerate() {
            let rel = safe_path(&f.path)?;
            let name = rel.file_name().context("unsafe file name")?.to_string_lossy().into_owned();
            let folder = out.join(rel.parent().unwrap_or(Path::new("")));
            fs::create_dir_all(&folder)?;
            let from = self.dir.join(i.to_string());
            let file = match patiently(|| OpenOptions::new().write(true).open(&from)) {
                Ok(f) => f,
                // Already moved by an attempt that was cut off.
                Err(e) if e.kind() == io::ErrorKind::NotFound && folder.join(&name).exists() => continue,
                // Windows Security removed it or locked it away. The rest is still worth having.
                Err(e) if cfg!(windows) && (e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(225 | 226))) => {
                    blocked += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if file.metadata()?.len() != f.size {
                bail!("“{}” is incomplete", short(&f.path));
            }
            mark_received(&from, f.executable);
            if f.modified > 0
                && let Some(when) = UNIX_EPOCH.checked_add(Duration::from_nanos(f.modified as u64))
            {
                let _ = file.set_modified(when.min(SystemTime::now()));
            }
            drop(file);
            let to = free_name(&folder, &name);
            patiently(|| fs::rename(&from, &to))?;
        }
        // An app is a folder on a Mac, and macOS looks at the mark on that folder.
        #[cfg(target_os = "macos")]
        for folder in WalkDir::new(out).min_depth(1).into_iter().flatten().filter(|e| e.file_type().is_dir()) {
            mark_received(folder.path(), false);
        }
        Ok(blocked)
    }
}

/// Same treatment a browser or AirDrop gives a download, so macOS checks apps before opening them.
#[cfg(target_os = "macos")]
fn mark_received(path: &Path, executable: bool) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let marked = xattr::set(path, "com.apple.quarantine", format!("0081;{secs:x};Toss;").as_bytes()).is_ok();
    if executable && marked {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
}
#[cfg(windows)]
fn mark_received(path: &Path, _: bool) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n");
}
#[cfg(not(any(target_os = "macos", windows)))]
fn mark_received(_: &Path, _: bool) {}

/// A dot in front hides a folder everywhere but on Windows.
#[cfg(windows)]
fn hide(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the name is a valid, zero-terminated string for the whole call.
    unsafe { SetFileAttributesW(name.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
}

pub fn private_folder(path: &Path) -> io::Result<()> {
    if !path.is_dir() {
        fs::create_dir(path)?;
    }
    // The shared storage of a phone has rules of its own instead of these.
    #[cfg(all(unix, not(target_os = "android")))]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    hide(path);
    Ok(())
}

/// Replaces a file in one step, readable only by this user.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("new");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_data()?;
    drop(file);
    patiently(|| fs::rename(&temp, path))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64) -> FileMeta {
        FileMeta { path: path.into(), size, modified: 0, executable: false }
    }

    #[test]
    fn pieces_cover_every_byte_once() {
        let sizes = [0, 5, PIECE - 5, PIECE, 1, 0, PIECE * 2 + 7, 0];
        let m = Manifest { files: sizes.iter().map(|s| file("a", *s)).collect(), folders: vec![] };
        let l = Layout::new(&m).unwrap();
        let mut seen = vec![0u64; sizes.len()];
        for i in 0..pieces(l.total) {
            let spans = l.spans(i);
            assert_eq!(spans.iter().map(|s| s.len).sum::<u64>(), l.piece_len(i));
            for s in spans {
                assert_eq!(s.offset, seen[s.file], "gap or overlap");
                seen[s.file] += s.len;
            }
        }
        assert_eq!(seen, sizes);
    }

    #[test]
    fn hostile_names_are_refused_or_defused() {
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "a//b", ".", "a/."] {
            assert!(safe_path(bad).is_err(), "{bad}");
        }
        assert_eq!(safe_path("a\\..\\b").unwrap(), PathBuf::from("a_.._b"));
        assert_eq!(safe_path("x\u{202e}gpj.exe").unwrap(), PathBuf::from("x_gpj.exe"));
        assert!(check(&Manifest { files: vec![file("a", u64::MAX), file("b", 2)], folders: vec![] }).is_err());
    }

    fn lab(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("toss-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finishing_can_be_repeated_after_a_crash() {
        let d = lab("finish");
        let m = Manifest { files: vec![file("P/a", 1), file("P/b", 1), file("c", 1)], folders: vec!["P".into()] };
        for stop_after_names in [false, true] {
            let (s, ..) = Staging::create(&d, "x", &[1; 16], &m, true, u64::MAX).unwrap();
            for i in 0..3 {
                fs::write(s.dir.join(i.to_string()), i.to_string()).unwrap();
            }
            // Cut off after the first file got its name, or after the first item reached Downloads.
            if stop_after_names {
                s.place(&s.dir.join("out")).unwrap();
                File::create(s.dir.join("placed")).unwrap();
                fs::rename(s.dir.join("out/P"), free_name(&d, "P")).unwrap();
            } else {
                fs::create_dir_all(s.dir.join("out/P")).unwrap();
                fs::rename(s.dir.join("0"), s.dir.join("out/P/a")).unwrap();
            }
            let (s, _) = Staging::resume(&d, "x", &[1; 16], &m).unwrap();
            s.finish(&d).unwrap();
        }
        for (f, body) in [("P/a", "0"), ("P/b", "1"), ("c", "2"), ("P 2/a", "0"), ("P 2/b", "1"), ("c 2", "2")] {
            assert_eq!(fs::read_to_string(d.join(f)).unwrap(), body, "{f}");
        }
        assert_eq!(fs::read_dir(d.join(".toss")).unwrap().count(), 0);
        fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_counted_and_left_out() {
        let d = lab("links");
        fs::create_dir(d.join("P")).unwrap();
        fs::write(d.join("P/a"), "a").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", d.join("P/link")).unwrap();
        std::os::unix::fs::symlink(d.join("P"), d.join("Shortcut")).unwrap();
        let s = scan(&[Item::Path(d.join("Shortcut"))], None).unwrap();
        assert_eq!((s.manifest.files.len(), s.skipped, title(&s.manifest).as_str()), (1, 1, "Shortcut"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn names_get_numbers_before_the_extension() {
        assert_eq!(numbered("clip.mov", 2), "clip 2.mov");
        assert_eq!(numbered("Folder v1.2 final cut", 2), "Folder v1.2 final cut 2");
        assert_eq!(numbered(".env", 2), ".env 2");
    }
}
