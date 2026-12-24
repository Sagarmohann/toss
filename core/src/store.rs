//! What the app remembers between launches.

use std::{
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use data_encoding::BASE32_NOPAD;
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

use crate::{
    agents::{Agents, By},
    files::{self, Item},
    wire::Key,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contact {
    pub id: EndpointId,
    pub name: String,
    #[serde(default)]
    pub platform: String,
    /// Take files from them without asking.
    #[serde(default)]
    pub trusted: bool,
    /// The invite they gave us, until they confirm it.
    #[serde(default)]
    pub token: Option<Key>,
    /// They used our invite and we have not said yet whether that is the right person.
    #[serde(default)]
    pub unconfirmed: bool,
}

/// A device this one stays away from. Kept by its code, which its owner can read in the settings there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Blocked {
    pub code: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invite {
    pub token: Key,
    pub until: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Queued {
    pub job: u64,
    pub to: EndpointId,
    pub paths: Vec<Item>,
    #[serde(default = "rand::random")]
    pub ticket: Key,
    /// Set when an agent asked for it.
    #[serde(default)]
    pub by: Option<By>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    #[serde(default)]
    pub hidden: bool,
    /// Something was received before. Until then Downloads is left alone, because macOS asks the person
    /// about it, and that should not be the first thing they see.
    #[serde(default)]
    pub received: bool,
    #[serde(default)]
    pub contacts: Vec<Contact>,
    #[serde(default)]
    pub invites: Vec<Invite>,
    #[serde(default)]
    pub queue: Vec<Queued>,
    /// Tickets of what arrived lately, in case the sender did not hear that it did.
    #[serde(default)]
    pub arrived: Vec<Key>,
    #[serde(default)]
    pub agents: Agents,
    #[serde(default)]
    pub blocked: Vec<Blocked>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn load(home: &Path) -> Result<Saved> {
    match fs::read(home.join("toss.json")) {
        Ok(b) => serde_json::from_slice(&b).context("toss.json is damaged"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e.into()),
    }
}

/// Keeps a second copy from using the same key and overwriting the same list.
pub fn lock(home: &Path) -> Result<fs::File> {
    let file = fs::File::create(home.join("lock"))?;
    if file.try_lock().is_err() {
        bail!("Toss is already running");
    }
    Ok(file)
}

/// A short form of a device's key, for two people to compare.
pub fn code(id: &EndpointId) -> String {
    let b = id.as_bytes();
    format!("{:02X}{:02X} {:02X}{:02X} {:02X}{:02X}", b[0], b[1], b[2], b[3], b[4], b[5])
}

pub fn save(home: &Path, saved: &Saved) -> Result<()> {
    files::write_private(&home.join("toss.json"), &serde_json::to_vec_pretty(saved)?)
}

/// This device's key. Its public half is how others reach and recognize it.
pub fn key(home: &Path) -> Result<SecretKey> {
    let path = home.join("key");
    match fs::read(&path) {
        Ok(b) => match <[u8; 32]>::try_from(b.as_slice()) {
            Ok(b) => Ok(SecretKey::from_bytes(&b)),
            Err(_) => bail!("the key file is damaged"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            files::write_private(&path, &key.to_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

const LINK: &str = "toss:";

#[derive(Serialize, Deserialize)]
struct Link {
    id: [u8; 32],
    token: Key,
    name: String,
}

pub fn make_link(id: EndpointId, token: Key, name: &str) -> String {
    let link = Link { id: *id.as_bytes(), token, name: name.into() };
    let body = postcard::to_stdvec(&link).expect("a link always fits");
    format!("{LINK}{}", BASE32_NOPAD.encode(&body).to_lowercase())
}

pub fn read_link(text: &str) -> Result<(EndpointId, Key, String)> {
    const WRONG: &str = "That isn't a Toss invite link. Copy the whole link and paste it again.";
    let at = text.find(LINK).context(WRONG)?;
    let body: String = text[at + LINK.len()..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    let body = BASE32_NOPAD.decode(body.to_uppercase().as_bytes()).context(WRONG)?;
    let link: Link = postcard::from_bytes(&body).context(WRONG)?;
    Ok((EndpointId::from_bytes(&link.id).context(WRONG)?, link.token, clean_name(&link.name)))
}

/// Names come from other devices, so keep them short and free of invisible tricks.
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control() && !files::is_hidden_mark(*c)).take(40).collect();
    let name = name.trim();
    if name.is_empty() { "Unnamed device".into() } else { name.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_survive_being_pasted_into_a_chat() {
        let id = SecretKey::generate().public();
        let link = make_link(id, [7; 16], "Aman's PC");
        let (i, t, n) = read_link(&format!("Hi! Add me: {link}\nthanks")).unwrap();
        assert_eq!((i, t, n.as_str()), (id, [7; 16], "Aman's PC"));
        assert!(read_link("hello").is_err());
        assert!(read_link(&link[..40]).is_err());
    }
}
