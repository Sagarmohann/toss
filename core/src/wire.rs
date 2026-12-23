//! What travels between two devices. Everything runs inside iroh's encrypted QUIC connection.

use anyhow::bail;
use iroh::endpoint::{RecvStream, SendStream};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error, SeqAccess, Visitor},
};

pub const ALPN: &[u8] = b"toss/1";
/// A transfer is treated as one long run of bytes, cut into pieces of this size.
pub const PIECE: u64 = 4 * 1024 * 1024;
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 200_000;

pub type Key = [u8; 16];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub name: String,
    pub platform: String,
    /// Proof that the other side sent us an invite.
    pub token: Option<Key>,
    /// Different every time the app starts, so a restart is noticed at once.
    pub session: u64,
    /// The device this goes to is in the sender's list.
    pub friend: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileMeta {
    /// Always separated by `/`, never absolute.
    pub path: String,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub modified: i64,
    pub executable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    #[serde(deserialize_with = "limited")]
    pub files: Vec<FileMeta>,
    #[serde(deserialize_with = "limited")]
    pub folders: Vec<String>,
}

/// Stops reading a list that is too long, instead of finding out once it fills the memory.
fn limited<'de, D: Deserializer<'de>, T: Deserialize<'de>>(from: D) -> Result<Vec<T>, D::Error> {
    struct List<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for List<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element()? {
                if out.len() == MAX_ENTRIES {
                    return Err(A::Error::custom("too many files"));
                }
                out.push(item);
            }
            Ok(out)
        }
    }
    from.deserialize_seq(List(std::marker::PhantomData))
}

impl Manifest {
    pub fn total(&self) -> anyhow::Result<u64> {
        let mut total = 0u64;
        for f in &self.files {
            total = match total.checked_add(f.size) {
                Some(t) if t < 1 << 50 => t,
                _ => bail!("too large"),
            };
        }
        Ok(total)
    }
}

pub fn pieces(total: u64) -> u32 {
    total.div_ceil(PIECE) as u32
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Hello(Hello),
    /// `key` stands for the list of files, `ticket` for this one act of sending it.
    Offer { key: Key, ticket: Key, manifest: Manifest },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    /// `have` marks the pieces that already arrived earlier.
    Yes { have: Vec<u8> },
    No,
    /// They said yes, but this device can't store files.
    CantSave,
    NoSpace { free: u64 },
    /// The list of files is longer than this device takes from the sender.
    TooMany,
    /// Everything arrived earlier. Only the word about it got lost.
    Done,
}

/// Sent on the offer's stream once a transfer is running.
#[derive(Debug, Serialize, Deserialize)]
pub enum Note {
    Progress(u64),
    Done,
    Cancel,
    /// A file changed on the way. What arrived stays useful, and a fresh offer follows at once.
    Changed,
    /// Something went wrong on that side. No text, since it would be shown as if Toss itself had said it.
    Failed,
}

/// Starts every piece stream.
#[derive(Debug, Serialize, Deserialize)]
pub struct PieceHead {
    pub key: Key,
    pub index: u32,
}

#[derive(Debug)]
pub struct TooLong;

impl std::fmt::Display for TooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the message is too long")
    }
}

impl std::error::Error for TooLong {}

pub async fn put<T: Serialize>(to: &mut SendStream, value: &T) -> anyhow::Result<()> {
    let body = postcard::to_stdvec(value)?;
    if body.len() > MAX_MESSAGE {
        bail!("there are too many files to send at once");
    }
    to.write_all(&(body.len() as u32).to_be_bytes()).await?;
    to.write_all(&body).await?;
    Ok(())
}

pub async fn get<T: DeserializeOwned>(from: &mut RecvStream, limit: usize) -> anyhow::Result<T> {
    let mut len = [0u8; 4];
    from.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > limit.min(MAX_MESSAGE) {
        bail!(TooLong);
    }
    // Grow with what really arrives, so a false length cannot reserve memory.
    let mut body = Vec::with_capacity(len.min(64 * 1024));
    while body.len() < len {
        match from.read_chunk(len - body.len()).await? {
            Some(part) => body.extend_from_slice(&part),
            None => bail!("the message was cut short"),
        }
    }
    Ok(postcard::from_bytes(&body)?)
}

pub const SMALL: usize = 4096;
pub const LARGE: usize = MAX_MESSAGE;
