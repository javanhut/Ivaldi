//! Ivaldi peer-to-peer transport — `ivaldi://` URLs.
//!
//! Lets two users share an Ivaldi repo directly over TCP, with no third-party
//! Git host in the loop. Encryption + mutual authentication ride on the
//! Noise XX handshake (`Noise_XX_25519_ChaChaPoly_BLAKE2s`); each peer is
//! identified by a long-lived X25519 static key (see `identity.rs`).
//!
//! Trust model: the serving peer maintains an `authorized_peers` allowlist
//! (see `peers.rs`); only handshakes whose remote static key appears in
//! that list are honoured. Pure pubkey allowlist — no TOFU prompt yet
//! (the client just rejects/accepts based on the URL it was given).
//!
//! Wire format (after handshake):
//!
//! ```text
//!   <4-byte BE u32 length><payload bytes>
//! ```
//!
//! Payload bytes are JSON-encoded `Message` values. JSON keeps the v1
//! debuggable; binary framing can replace it later without changing the
//! handshake. Each `WriteFrame` is also passed through Noise's
//! `write_message`, which adds the AEAD tag — see `Channel::write_frame`.
//!
//! Protocol shape (v1):
//!
//! - Client opens TCP, performs Noise XX as initiator using its static key.
//! - Server accepts, performs Noise XX as responder, looks up the remote
//!   static key in its `PeerStore`, drops the connection if absent.
//! - Fetch: client sends `ListTimelines` or `WantTimeline`; server replies
//!   `Timelines { … }` or `Bundle { leaves, blobs }` chunks then `Done`.
//! - Push: client sends `PushStart`, `PushBundle` chunks, `PushDone`; the
//!   server lands the chain at `peers/<sender>/<timeline>` and replies
//!   `PushAccepted` or `PushRejected`.
//!
//! Index-space translation: leaf parent links (`prev_idx`/`merge_idxs`)
//! cross the wire as *sender-local* MMR indices. Both landing sites
//! translate them into the recipient's index space via [`LeafLander`]
//! (explicit `sender_idx → local idx` map, hard error on any unmapped
//! parent), and the `Done`/`PushDone` tip claim is checked against the
//! leaves that actually arrived — a truncated transfer fails loudly.
//!
//! Crash model: a push lands in one atomic store transaction once all of it
//! has arrived, so an interrupted one leaves nothing. A fetch lands leaf by
//! leaf (`commit_raw`) and removes its half-forged target directory on any
//! failure.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::hash::B3Hash;
use crate::identity::Identity;
use crate::peers::PeerStore;

/// Default port for `ivaldi serve` / `ivaldi://host` URLs.
pub const DEFAULT_PORT: u16 = 9418;

/// Scheme of an address on a hub: `hub://address[:port]/owner/repo[/timeline]`.
pub const HUB_SCHEME: &str = "hub://";

const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
/// Noise prologue — both sides must agree or the handshake itself fails, so
/// a v1 (JSON-frame) peer can never half-connect to a v2 (protobuf) peer.
/// Bump together with `p2p_proto::PROTOCOL_VERSION` on framing changes.
const NOISE_PROLOGUE: &[u8] = b"ivaldi/2";
const MAX_FRAME: usize = 16 * 1024 * 1024; // 16 MiB per logical message
const NOISE_MSG_MAX: usize = 65535; // Noise transport limit

/// Objects larger than this are streamed as [`Message::BlobChunk`] slices
/// instead of riding inline in a bundle.
const INLINE_BLOB_MAX: usize = 1024 * 1024;
/// Data bytes per BlobChunk frame (well under MAX_FRAME with envelope
/// overhead).
const BLOB_CHUNK_DATA: usize = 4 * 1024 * 1024;
/// Hard cap on a single object transiting ivaldi://.
/// ponytail: assembly buffers the object in memory, so this caps peak RAM
/// per connection; spool to a temp file if repos ever need bigger objects.
const MAX_WIRE_BLOB: u64 = 1024 * 1024 * 1024;
/// Hard cap on the seal records of one push, which are held in memory until
/// all of it has arrived. A record is a few hundred bytes.
const MAX_PUSH_LEAF_BYTES: usize = 256 * 1024 * 1024;

/// Parsed `ivaldi://` URL.
///
/// Forms:
/// - `ivaldi://host`                  → port=default, timeline=None
/// - `ivaldi://host:9999`             → custom port
/// - `ivaldi://host:9999/main`        → request a specific timeline
/// - `ivaldi://hub:9418/atmo/main`    → repo `atmo` on a hub, timeline `main`
/// - `ivaldi://hub:9418/atmo/`        → repo `atmo`, server picks the timeline
///
/// One path segment stays the timeline, so every `ivaldi serve` URL written
/// before hubs existed keeps meaning exactly what it meant. A second segment
/// is what promotes the first to a repo name.
///
/// A hub has its own scheme, which always names the owner and the repo and so
/// has no ambiguity to resolve:
/// - `hub://hub.example.com/raven/atmo`       → `atmo`, owned by `raven`
/// - `hub://hub.example.com/raven/atmo/main`  → its timeline `main`
///
/// People may leave the scheme off; see [`PeerUrl::detect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerUrl {
    pub host: String,
    pub port: u16,
    /// Account that owns `repo`. Set exactly when this is a `hub://` address.
    pub owner: Option<String>,
    /// Hosted repo to open. `None` for a single-repo peer.
    pub repo: Option<String>,
    pub timeline: Option<String>,
}

impl PeerUrl {
    pub fn parse(url: &str) -> Option<Self> {
        if let Some(rest) = url.strip_prefix(HUB_SCHEME) {
            return Self::parse_hub(rest);
        }
        let rest = url.strip_prefix("ivaldi://")?;
        let (hostport, repo, timeline) = match rest.split_once('/') {
            Some((hp, path)) => {
                let path = path.trim_start_matches('/');
                match path.split_once('/') {
                    // Two segments: `<repo>/<timeline>`. A trailing slash
                    // leaves the timeline empty, meaning "server decides".
                    Some((r, t)) if !r.is_empty() => (
                        hp,
                        Some(r.to_string()),
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        },
                    ),
                    // One segment (or a leading slash): the timeline.
                    _ => (
                        hp,
                        None,
                        if path.is_empty() {
                            None
                        } else {
                            Some(path.to_string())
                        },
                    ),
                }
            }
            None => (rest, None, None),
        };
        let (host, port) = split_host_port(hostport)?;
        Some(Self {
            host,
            port,
            owner: None,
            repo,
            timeline,
        })
    }

    /// `address[:port]/owner/repo[/timeline]`, the part after `hub://`.
    fn parse_hub(rest: &str) -> Option<Self> {
        if rest.contains(char::is_whitespace) {
            return None;
        }
        let mut parts = rest.trim_end_matches('/').splitn(4, '/');
        let (host, port) = split_host_port(parts.next()?)?;
        let owner = parts.next().filter(|s| !s.is_empty())?;
        let repo = parts.next().filter(|s| !s.is_empty())?;
        let timeline = match parts.next() {
            Some(t) => {
                crate::refname::validate_timeline_name(t).ok()?;
                Some(t.to_string())
            }
            None => None,
        };
        Some(Self {
            host,
            port,
            owner: Some(owner.to_string()),
            repo: Some(repo.to_string()),
            timeline,
        })
    }

    /// Whether this addresses a repository on a hub, where a push moves the
    /// timeline it names, rather than a peer's `ivaldi serve`, where it lands
    /// under `peers/` for that person to fuse.
    pub fn is_hosted(&self) -> bool {
        self.repo.is_some()
    }

    /// Read an address a person typed: `hub://…`, `ivaldi://…`, or either with
    /// the scheme left off. How many segments follow the host says which:
    ///
    /// - two or more is a repository on a hub, `hub.example.com/raven/atmo`
    ///   or `hub.example.com/raven/atmo/main`, read as `hub://`;
    /// - none or one is a peer, `10.0.0.5:9500/main`, read as `ivaldi://`.
    ///
    /// Without the scheme, the first segment has to be unmistakably a host,
    /// because the same position holds the owner in a GitHub `owner/repo`:
    /// it carries a dot (a domain or an IPv4 address — GitHub names cannot
    /// contain one), an explicit port, or is `localhost`. Anything a Git
    /// form already claims is left alone: another scheme, `user@host`,
    /// `github.com/…` and `gitlab.com/…`.
    pub fn detect(input: &str) -> Option<Self> {
        let raw = input.trim();
        if raw.starts_with("ivaldi://") || raw.starts_with(HUB_SCHEME) {
            return Self::parse(raw);
        }
        if raw.is_empty()
            || raw.contains("://")
            || raw.contains('@')
            || raw.contains(char::is_whitespace)
        {
            return None;
        }
        let hostport = raw.split('/').next().unwrap_or("");
        let host = match hostport.rsplit_once(':') {
            // A colon is only a port here; `host:owner/repo` is SCP-style SSH.
            Some((h, port)) => {
                port.parse::<u16>().ok()?;
                h
            }
            None => hostport,
        };
        let lower = host.to_ascii_lowercase();
        let is_host = lower == "localhost"
            || (lower.contains('.') && !lower.starts_with('.') && !lower.ends_with('.'));
        let git_host = matches!(
            lower.as_str(),
            "github.com" | "www.github.com" | "gitlab.com" | "www.gitlab.com"
        );
        let explicit_port = hostport.contains(':');
        if !(is_host || explicit_port) || git_host {
            return None;
        }
        if raw.trim_end_matches('/').split('/').count() > 2 {
            return Self::parse_hub(raw);
        }
        Self::parse(&format!("ivaldi://{}", raw))
    }

    /// Where `ivaldi download` puts a clone when not told: the repo's name on
    /// a hub, else the timeline's last segment, else the host. Never the
    /// whole timeline — `release/1.0` must not become nested directories.
    pub fn default_dir(&self) -> String {
        let last = |s: &str| {
            s.trim_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string()
        };
        self.repo
            .as_deref()
            .map(last)
            .or_else(|| self.timeline.as_deref().map(last))
            .filter(|d| !d.is_empty() && d != "." && d != "..")
            .unwrap_or_else(|| self.host.clone())
    }

    /// The canonical `ivaldi://` spelling, for storing what [`detect`] read.
    ///
    /// [`detect`]: Self::detect
    pub fn to_url(&self) -> String {
        if let (Some(owner), Some(repo)) = (&self.owner, &self.repo) {
            let mut url = format!("{HUB_SCHEME}{}", self.host);
            if self.port != DEFAULT_PORT {
                url.push_str(&format!(":{}", self.port));
            }
            url.push_str(&format!("/{owner}/{repo}"));
            if let Some(t) = &self.timeline {
                url.push_str(&format!("/{t}"));
            }
            return url;
        }
        let mut url = format!("ivaldi://{}:{}", self.host, self.port);
        match (&self.repo, &self.timeline) {
            (Some(r), Some(t)) => url.push_str(&format!("/{}/{}", r, t)),
            (Some(r), None) => url.push_str(&format!("/{}/", r)),
            (None, Some(t)) => url.push_str(&format!("/{}", t)),
            (None, None) => {}
        }
        url
    }

    pub fn socket_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// `host[:port]`, defaulting the port.
fn split_host_port(hostport: &str) -> Option<(String, u16)> {
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (hostport, DEFAULT_PORT),
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// One serialized leaf: its canonical bytes plus the sender-local MMR index
/// it lives at. `prev_idx`/`merge_idxs` inside the canonical bytes are
/// *sender-local* indices; the receiving side MUST translate them through an
/// explicit sender→local index map (see [`LeafLander`]) before persisting —
/// committing them raw would silently graft the chain onto whatever leaves
/// happen to occupy those indices in the recipient's repo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireLeaf {
    /// Canonical-encoded bytes of the leaf (same shape as on disk).
    pub canonical: Vec<u8>,
    /// The sender-local MMR index of this leaf; the key the sender's
    /// `prev_idx`/`merge_idxs` refer to.
    #[serde(default = "wire_leaf_missing_idx")]
    pub sender_idx: u64,
}

/// Sentinel for a `WireLeaf` sent by an old peer that predates `sender_idx`.
/// Landing such a leaf fails loudly instead of guessing at its lineage.
fn wire_leaf_missing_idx() -> u64 {
    u64::MAX
}

/// One serialized blob, addressed by its BLAKE3 (so the receiver can verify
/// before writing into its CAS).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireBlob {
    pub hash_hex: String,
    pub data: Vec<u8>,
}

/// Top-level protocol message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Message {
    /// Both directions, immediately after the Noise handshake: wire
    /// protocol version check. A mismatch is refused explicitly.
    ///
    /// `repo` names which hosted repository the initiator wants. Empty from
    /// a responder, and empty from any client addressing a single-repo
    /// `ivaldi serve` — only a hub with several repos on one port needs it.
    /// `owner` is who the client expects that repo to belong to (empty when
    /// it did not say), and `features` the optional requests a side answers.
    Hello {
        version: u32,
        repo: String,
        owner: String,
        features: Vec<String>,
    },

    /// Client → server: list local timelines.
    ListTimelines,
    /// Server → client: response to `ListTimelines`.
    Timelines { names: Vec<String> },

    /// Client → server: list the seals of `timeline`, oldest first, without
    /// their objects. Answered by `Bundle`s of leaves and a `Done`. Lets the
    /// client work out which seals it lacks before asking for contents. Only
    /// for a peer advertising [`crate::p2p_proto::FEATURE_LIST_SEALS`].
    ListSeals { timeline: String },

    /// Client → server: send everything reachable from `timeline`. The
    /// optional `have` list lets the client say "I already have these
    /// leaf-hashes" so the server can prune.
    WantTimeline { timeline: String, have: Vec<String> },

    /// Server → client: data payload(s). Multiple `Bundle` messages may be
    /// sent in sequence before a final `Done`.
    Bundle {
        leaves: Vec<WireLeaf>,
        blobs: Vec<WireBlob>,
    },
    /// Server → client: end of stream.
    Done {
        /// The branch tip's leaf hash (BLAKE3 hex), so the client can wire
        /// up `refs/heads/<timeline>` correctly.
        head_b3_hex: String,
    },

    /// Client → server: about to push the named timeline. Subsequent
    /// `PushBundle` / `PushDone` messages target this timeline.
    PushStart { timeline: String },

    /// Bounded inventory, oldest leaves first. Existing leaves establish
    /// sender-to-local parent mappings without publishing any new history.
    PushInventory {
        leaves: Vec<WireLeaf>,
        objects: Vec<String>,
    },
    PushMissing {
        leaves: Vec<u64>,
        objects: Vec<String>,
    },

    /// Client → server: a chunk of leaves + objects to land. Multiple
    /// `PushBundle` messages may follow `PushStart` before `PushDone`.
    PushBundle {
        leaves: Vec<WireLeaf>,
        blobs: Vec<WireBlob>,
    },

    /// Client → server: end of push. `head_b3_hex` is the BLAKE3 of the
    /// timeline's tip leaf; the server uses it to wire up
    /// `peers/<sender>/<timeline>`.
    PushDone { head_b3_hex: String },

    /// Server → client: push landed at the given local timeline.
    PushAccepted { landed_as: String },

    /// Server → client: push rejected (verification, missing parents,
    /// unknown timeline tip, etc.).
    PushRejected { reason: String },

    /// Server → client: error (logical, not transport).
    Error { message: String },

    /// Either direction: one slice of a large object too big to ride inline
    /// in a bundle. Chunks for one object are contiguous and never
    /// interleaved with another object's; the receiving [`BlobAssembler`]
    /// enforces contiguity, the declared length, a hard size cap, and the
    /// BLAKE3 before the object becomes visible.
    BlobChunk {
        hash_hex: String,
        total_len: u64,
        offset: u64,
        data: Vec<u8>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum P2pError {
    #[error("p2p I/O: {0}")]
    Io(String),
    #[error("noise handshake: {0}")]
    Handshake(String),
    #[error("peer not authorized")]
    PeerNotAuthorized,
    #[error("protocol: {0}")]
    Protocol(String),
}

impl From<std::io::Error> for P2pError {
    fn from(e: std::io::Error) -> Self {
        P2pError::Io(e.to_string())
    }
}

/// A duplex of protocol messages.
///
/// The request/response logic does not care what carries the frames or what
/// secures them. `ivaldi://` uses [`Channel`] — Noise over TCP — because a
/// bare TCP socket offers nothing on its own. A carrier that already
/// authenticates and encrypts, such as SSH or TLS, can implement this over
/// its own stream instead of nesting Noise inside a tunnel that has already
/// done the work.
///
/// Deliberately just the message pair. Anything transport-shaped —
/// half-close, peer keys, the repo a client asked for — stays on the
/// concrete type that actually has it.
pub trait MessageChannel {
    fn send(&mut self, msg: &Message) -> Result<(), P2pError>;
    fn recv(&mut self) -> Result<Message, P2pError>;
}

impl MessageChannel for Channel {
    fn send(&mut self, msg: &Message) -> Result<(), P2pError> {
        // Inherent method wins at the call site, so this is not recursive.
        Channel::send(self, msg)
    }
    fn recv(&mut self) -> Result<Message, P2pError> {
        Channel::recv(self)
    }
}

/// Encrypted, framed channel over a TCP stream after a successful Noise
/// handshake.
pub struct Channel {
    stream: TcpStream,
    noise: snow::TransportState,
    /// Static public key of the peer on the other end, for authorization
    /// checks and display.
    pub remote_static: [u8; crate::identity::KEY_LEN],
    /// Repo the peer named in its `Hello`. Empty unless the peer is a client
    /// addressing a specific repo on a multi-repo host.
    pub remote_repo: String,
    /// Account the client expects to own `remote_repo`. Empty when it did not
    /// say. A hub should refuse a mismatch the way it refuses an unknown repo.
    pub remote_owner: String,
    /// Optional requests the peer said it answers.
    pub remote_features: Vec<String>,
}

impl Channel {
    /// Initiator side. Performs Noise XX with the supplied static keypair.
    /// Addresses the peer's only repo; see [`Channel::connect_to_repo`].
    pub fn connect(addr: impl ToSocketAddrs, identity: &Identity) -> Result<Self, P2pError> {
        Self::connect_to_repo(addr, identity, "")
    }

    /// Initiator side, naming which hosted repo to open. `repo` is empty for
    /// a single-repo peer and a repo name for a host serving several on one
    /// port.
    pub fn connect_to_repo(
        addr: impl ToSocketAddrs,
        identity: &Identity,
        repo: &str,
    ) -> Result<Self, P2pError> {
        Self::connect_as(addr, identity, repo, "")
    }

    fn connect_as(
        addr: impl ToSocketAddrs,
        identity: &Identity,
        repo: &str,
        owner: &str,
    ) -> Result<Self, P2pError> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let noise = handshake_initiator(&stream, identity)?;
        let remote_static = extract_remote_static(&noise)?;
        let mut chan = Self {
            stream,
            noise,
            remote_static,
            remote_repo: String::new(),
            remote_owner: String::new(),
            remote_features: Vec::new(),
        };
        chan.exchange_hello(repo, owner)?;
        Ok(chan)
    }

    /// Responder side. Caller has already accepted a TCP connection. After
    /// this returns, `remote_repo` holds the repo the client asked for.
    pub fn accept(stream: TcpStream, identity: &Identity) -> Result<Self, P2pError> {
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let noise = handshake_responder(&stream, identity)?;
        let remote_static = extract_remote_static(&noise)?;
        let mut chan = Self {
            stream,
            noise,
            remote_static,
            remote_repo: String::new(),
            remote_owner: String::new(),
            remote_features: Vec::new(),
        };
        chan.exchange_hello("", "")?;
        Ok(chan)
    }

    /// Both sides send `Hello` and require the peer's in return, immediately
    /// after the handshake. The Noise prologue already guarantees both peers
    /// speak the protobuf framing; this catches in-era version drift with an
    /// actionable error instead of a mid-stream decode failure.
    fn exchange_hello(&mut self, repo: &str, owner: &str) -> Result<(), P2pError> {
        let version = crate::p2p_proto::PROTOCOL_VERSION;
        self.send(&Message::Hello {
            version,
            repo: repo.to_string(),
            owner: owner.to_string(),
            features: vec![crate::p2p_proto::FEATURE_LIST_SEALS.to_string()],
        })?;
        match self.recv()? {
            Message::Hello {
                version: v,
                repo: r,
                owner,
                features,
            } if v == version => {
                self.remote_repo = r;
                self.remote_owner = owner;
                self.remote_features = features;
                Ok(())
            }
            Message::Hello { version: v, .. } => Err(P2pError::Protocol(format!(
                "peer speaks ivaldi protocol v{}, this build speaks v{} — \
                 upgrade the older peer",
                v, version
            ))),
            other => Err(P2pError::Protocol(format!(
                "expected Hello after handshake, got {:?}",
                other
            ))),
        }
    }

    /// Send one logical message. Encrypts via Noise, frames with a 4-byte
    /// big-endian length prefix.
    pub fn send(&mut self, msg: &Message) -> Result<(), P2pError> {
        let payload = crate::p2p_proto::encode(msg);
        if payload.len() > MAX_FRAME {
            // Senders keep bundles small and stream large objects as
            // BlobChunk slices, so this is an internal invariant, not a
            // user-reachable limit.
            return Err(P2pError::Protocol(format!(
                "outbound message too large ({} > {})",
                payload.len(),
                MAX_FRAME
            )));
        }

        // Encrypt in NOISE_MSG_MAX-sized chunks (snow's transport limit).
        // Each chunk is its own length-prefixed frame; the receiver glues
        // them back together in `recv` until the outer logical message is
        // exhausted (we mark the last chunk by setting the high bit of the
        // length prefix).
        let mut offset = 0;
        while offset < payload.len() {
            let take = (payload.len() - offset).min(NOISE_MSG_MAX - 16); // leave room for AEAD tag
            let last = offset + take == payload.len();
            let mut buf = vec![0u8; take + 16];
            let n = self
                .noise
                .write_message(&payload[offset..offset + take], &mut buf)
                .map_err(|e| P2pError::Protocol(format!("encrypt: {}", e)))?;
            buf.truncate(n);
            let mut hdr = (n as u32).to_be_bytes();
            if last {
                hdr[0] |= 0x80; // high bit = "end of logical message"
            }
            self.stream.write_all(&hdr)?;
            self.stream.write_all(&buf)?;
            offset += take;
        }
        self.stream.flush()?;
        Ok(())
    }

    /// Receive one logical message (possibly reassembled from multiple
    /// Noise-transport chunks).
    pub fn recv(&mut self) -> Result<Message, P2pError> {
        let mut payload = Vec::new();
        loop {
            let mut hdr = [0u8; 4];
            self.stream.read_exact(&mut hdr)?;
            let last = hdr[0] & 0x80 != 0;
            hdr[0] &= 0x7f;
            let len = u32::from_be_bytes(hdr) as usize;
            if len > NOISE_MSG_MAX {
                return Err(P2pError::Protocol(format!(
                    "inbound chunk too large ({} > {})",
                    len, NOISE_MSG_MAX
                )));
            }
            // Enforce the logical-message cap BEFORE reading the chunk, so the
            // reassembled payload can never exceed MAX_FRAME even transiently.
            if payload.len() + len > MAX_FRAME {
                return Err(P2pError::Protocol(format!(
                    "inbound message too large ({} > {})",
                    payload.len() + len,
                    MAX_FRAME
                )));
            }
            let mut ctxt = vec![0u8; len];
            self.stream.read_exact(&mut ctxt)?;
            let mut ptxt = vec![0u8; len];
            let n = self
                .noise
                .read_message(&ctxt, &mut ptxt)
                .map_err(|e| P2pError::Protocol(format!("decrypt: {}", e)))?;
            payload.extend_from_slice(&ptxt[..n]);
            if last {
                break;
            }
        }
        crate::p2p_proto::decode(&payload).map_err(|e| P2pError::Protocol(format!("decode: {}", e)))
    }

    pub fn shutdown(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn handshake_initiator(
    mut stream: &TcpStream,
    identity: &Identity,
) -> Result<snow::TransportState, P2pError> {
    let params: snow::params::NoiseParams = NOISE_PARAMS
        .parse()
        .map_err(|e: snow::Error| P2pError::Handshake(e.to_string()))?;
    let mut h = snow::Builder::new(params)
        .local_private_key(&identity.secret)
        .and_then(|b| b.prologue(NOISE_PROLOGUE))
        .and_then(|b| b.build_initiator())
        .map_err(|e| P2pError::Handshake(e.to_string()))?;

    let mut buf = vec![0u8; NOISE_MSG_MAX];

    // -> e
    let n = h
        .write_message(&[], &mut buf)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;
    write_handshake(&mut stream, &buf[..n])?;

    // <- e, ee, s, es
    let msg = read_handshake(&mut stream)?;
    let mut tmp = vec![0u8; NOISE_MSG_MAX];
    h.read_message(&msg, &mut tmp)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;

    // -> s, se
    let n = h
        .write_message(&[], &mut buf)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;
    write_handshake(&mut stream, &buf[..n])?;

    h.into_transport_mode()
        .map_err(|e| P2pError::Handshake(e.to_string()))
}

fn handshake_responder(
    mut stream: &TcpStream,
    identity: &Identity,
) -> Result<snow::TransportState, P2pError> {
    let params: snow::params::NoiseParams = NOISE_PARAMS
        .parse()
        .map_err(|e: snow::Error| P2pError::Handshake(e.to_string()))?;
    let mut h = snow::Builder::new(params)
        .local_private_key(&identity.secret)
        .and_then(|b| b.prologue(NOISE_PROLOGUE))
        .and_then(|b| b.build_responder())
        .map_err(|e| P2pError::Handshake(e.to_string()))?;

    let mut buf = vec![0u8; NOISE_MSG_MAX];
    let mut tmp = vec![0u8; NOISE_MSG_MAX];

    // <- e
    let msg = read_handshake(&mut stream)?;
    h.read_message(&msg, &mut tmp)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;

    // -> e, ee, s, es
    let n = h
        .write_message(&[], &mut buf)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;
    write_handshake(&mut stream, &buf[..n])?;

    // <- s, se
    let msg = read_handshake(&mut stream)?;
    h.read_message(&msg, &mut tmp)
        .map_err(|e| P2pError::Handshake(e.to_string()))?;

    h.into_transport_mode()
        .map_err(|e| P2pError::Handshake(e.to_string()))
}

fn write_handshake(stream: &mut &TcpStream, msg: &[u8]) -> Result<(), P2pError> {
    let len = (msg.len() as u32).to_be_bytes();
    stream.write_all(&len)?;
    stream.write_all(msg)?;
    stream.flush()?;
    Ok(())
}

fn read_handshake(stream: &mut &TcpStream) -> Result<Vec<u8>, P2pError> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > NOISE_MSG_MAX {
        return Err(P2pError::Handshake(format!(
            "handshake message too large ({})",
            n
        )));
    }
    let mut buf = vec![0u8; n];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

fn extract_remote_static(
    state: &snow::TransportState,
) -> Result<[u8; crate::identity::KEY_LEN], P2pError> {
    let raw = state
        .get_remote_static()
        .ok_or_else(|| P2pError::Handshake("missing remote static key".into()))?;
    if raw.len() != crate::identity::KEY_LEN {
        return Err(P2pError::Handshake(format!(
            "remote static key wrong length: {}",
            raw.len()
        )));
    }
    let mut out = [0u8; crate::identity::KEY_LEN];
    out.copy_from_slice(raw);
    Ok(out)
}

// =====================================================================
// Server side
// =====================================================================

/// Maximum number of concurrent client connections served at once. Hard cap
/// so a flood of opens can't spawn unbounded threads.
const SERVE_MAX_CONCURRENT: usize = 16;

/// `ivaldi serve` loop. Listens, then for each accepted connection spawns
/// a worker thread that authenticates against `authorized_peers` and serves
/// the request. Concurrency is capped at [`SERVE_MAX_CONCURRENT`] in-flight
/// handlers; new connections beyond that are dropped (TCP closed) so we
/// don't queue work invisibly to the operator.
///
/// **Locking note**: redb allows only one open `Database` per file (even
/// within one process), so all workers share a single `Arc<Mutex<Repo>>`.
/// This means repo-touching operations effectively serialize at the
/// per-connection granularity — fine for v1 (the connection lifecycle is
/// short and dominated by network), but a finer-grained read/write split
/// is the obvious next step if a server gets traffic.
pub fn serve(
    bind: &str,
    repo_root: std::path::PathBuf,
    identity: &Identity,
    peer_store_path: std::path::PathBuf,
) -> Result<(), P2pError> {
    use std::sync::Arc;
    use std::sync::Mutex;

    let repo = crate::repo::Repo::open(&repo_root)
        .map_err(|e| P2pError::Io(format!("open repo: {}", e)))?;
    let repo = Arc::new(Mutex::new(repo));
    serve_with_repo(bind, repo, identity, peer_store_path)
}

/// Like [`serve`], but with a caller-supplied repo handle. Lets tests
/// share the same `Arc<Mutex<Repo>>` between the server thread and the
/// test thread (redb is single-handle per file, so two opens in one
/// process collide).
pub fn serve_with_repo(
    bind: &str,
    repo: std::sync::Arc<std::sync::Mutex<crate::repo::Repo>>,
    identity: &Identity,
    peer_store_path: std::path::PathBuf,
) -> Result<(), P2pError> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind(bind)?;
    eprintln!(
        "ivaldi serve listening on {} as {}",
        listener.local_addr()?,
        identity.pubkey_hex()
    );
    eprintln!("press Ctrl-C to stop.");

    let inflight = Arc::new(AtomicUsize::new(0));

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                crate::logging::warn(&format!("accept failed: {}", e));
                continue;
            }
        };

        if inflight.load(Ordering::Acquire) >= SERVE_MAX_CONCURRENT {
            crate::logging::warn(&format!(
                "rejecting connection — at concurrency cap ({})",
                SERVE_MAX_CONCURRENT
            ));
            continue;
        }
        inflight.fetch_add(1, Ordering::AcqRel);

        let identity = identity.clone();
        let peer_store_path = peer_store_path.clone();
        let counter = inflight.clone();
        let repo = repo.clone();
        std::thread::spawn(move || {
            struct Guard<'a>(&'a Arc<AtomicUsize>);
            impl<'a> Drop for Guard<'a> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let _g = Guard(&counter);

            let peer_store = PeerStore::new(peer_store_path);
            if let Err(e) = accept_one(&repo, stream, &identity, &peer_store) {
                crate::logging::warn(&format!("connection error: {}", e));
            }
        });
    }
    Ok(())
}

/// Accept, authorize against this repo's allowlist, and serve. The
/// single-repo path `ivaldi serve` uses; hosts offering many repositories
/// write their own equivalent and call [`serve_connection`].
fn accept_one(
    repo: &std::sync::Mutex<crate::repo::Repo>,
    stream: TcpStream,
    identity: &Identity,
    peer_store: &PeerStore,
) -> Result<(), P2pError> {
    let peer_addr = stream.peer_addr().ok();
    let mut chan = Channel::accept(stream, identity)?;

    if !chan.remote_repo.is_empty() {
        let _ = chan.send(&Message::Error {
            message: format!(
                "this peer serves a single repository and has no '{}'",
                chan.remote_repo
            ),
        });
        chan.shutdown();
        return Err(P2pError::Protocol(format!(
            "peer asked for repo '{}' from a single-repo server",
            chan.remote_repo
        )));
    }

    if !peer_store
        .is_trusted(&chan.remote_static)
        .map_err(|e| P2pError::Protocol(e.to_string()))?
    {
        eprintln!(
            "rejecting connection from {:?}: pubkey {} not in authorized_peers",
            peer_addr,
            hex::encode(chan.remote_static)
        );
        let _ = chan.send(&Message::Error {
            message: "peer not authorized".into(),
        });
        chan.shutdown();
        return Err(P2pError::PeerNotAuthorized);
    }
    eprintln!(
        "peer {} ({:?}) connected",
        hex::encode(chan.remote_static),
        peer_addr
    );

    let label = peer_label(peer_store, &chan.remote_static);
    serve_connection(repo, &mut chan, &label, &mut |_, _| {})
}

fn lock_repo(
    repo: &Mutex<crate::repo::Repo>,
) -> Result<MutexGuard<'_, crate::repo::Repo>, P2pError> {
    repo.lock()
        .map_err(|_| P2pError::Protocol("repo mutex poisoned".into()))
}

/// Serve one already-accepted, already-authorized connection.
///
/// This is the whole of Ivaldi's server side: read requests, answer them
/// against `repo`. It does not decide who may connect, which repository they
/// reach, how many connections to allow, or what any of it is called — a
/// caller that hosts repositories owns those, because they are hosting
/// policy rather than version control.
///
/// `sender_label` names the peer for inbound pushes, which land at
/// `peers/<label>/<timeline>`. It is sanitized here; the caller cannot direct
/// a push outside that namespace no matter what it passes.
///
/// `repo` is locked only while a request is worked on, never while waiting on
/// the network, so a slow or stalled peer does not hold up anyone else using
/// the repository.
///
/// `on_land` runs when a push moves a landing timeline, with the repository
/// and that timeline's name. It runs under the lock the push landed under and
/// before the sender hears it was accepted, so a host that moves another
/// timeline in response does so before anyone can see one without the other.
/// It must not lock `repo` itself.
pub fn serve_connection(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    sender_label: &str,
    on_land: &mut dyn FnMut(&mut crate::repo::Repo, &str),
) -> Result<(), P2pError> {
    loop {
        let req = match chan.recv() {
            Ok(m) => m,
            Err(P2pError::Io(_)) => break, // peer disconnected
            Err(e) => return Err(e),
        };
        match req {
            Message::ListTimelines => {
                let names = lock_repo(repo)?
                    .list_timelines()
                    .map_err(|e| P2pError::Protocol(e.to_string()))?
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect();
                chan.send(&Message::Timelines { names })?;
            }
            Message::ListSeals { timeline } => {
                serve_list_seals(repo, chan, &timeline)?;
            }
            Message::WantTimeline { timeline, have } => {
                serve_want(repo, chan, &timeline, &have)?;
            }
            Message::PushStart { timeline } => {
                serve_push(repo, chan, &timeline, sender_label, on_land)?;
            }
            other => {
                chan.send(&Message::Error {
                    message: format!("unsupported request: {:?}", other),
                })?;
            }
        }
    }
    Ok(())
}

/// Friendly name for a peer: its allowlist entry if it has one, else a short
/// pubkey prefix. Offered so hosts label pushes the same way `ivaldi serve`
/// does, without reimplementing it.
pub fn peer_label(peer_store: &PeerStore, pubkey: &[u8; crate::identity::KEY_LEN]) -> String {
    peer_store
        .list()
        .ok()
        .and_then(|entries| {
            entries
                .iter()
                .find(|e| &e.pubkey == pubkey)
                .and_then(|e| e.name.clone())
        })
        .unwrap_or_else(|| hex::encode(&pubkey[..4]))
}

/// Verify every object reachable from `roots` is actually in `cas`.
///
/// Blob bytes are checked against their own hash as they arrive, and the tip
/// leaf is checked against what landed — but a leaf's `tree_root` is taken on
/// faith. Without this, a peer can land a leaf referencing objects it never
/// sent, producing a timeline that fetches fine and then fails to
/// materialize. It is also the check that has to exist before any form of
/// shared object storage could be safe: unverified references are exactly how
/// one repository ends up serving another's content.
fn verify_trees_present(
    cas: &crate::cas::FileCas,
    roots: &[B3Hash],
) -> Result<(), crate::cas::CasError> {
    verify_objects_present(cas, &tree_objects(cas, roots)?)
}

/// Every object reachable from `roots`. Fails if a tree node is missing;
/// file contents are only named, for [`verify_objects_present`] to check.
fn tree_objects(
    cas: &crate::cas::FileCas,
    roots: &[B3Hash],
) -> Result<BTreeSet<B3Hash>, crate::cas::CasError> {
    use crate::fsmerkle::FsStore;

    let store = FsStore::new(cas);
    let mut seen_trees: BTreeSet<B3Hash> = BTreeSet::new();
    let mut objects: BTreeSet<B3Hash> = BTreeSet::new();
    for root in roots {
        // Walking the tree fetches every interior node, so a missing tree
        // node fails here.
        collect_objects_from_tree(&store, *root, &mut seen_trees, &mut objects)
            .map_err(|e| crate::cas::CasError::Io(std::io::Error::other(e.to_string())))?;
    }
    Ok(objects)
}

fn verify_objects_present(
    cas: &crate::cas::FileCas,
    objects: &BTreeSet<B3Hash>,
) -> Result<(), crate::cas::CasError> {
    use crate::cas::Cas;

    for hash in objects {
        if !cas.has(*hash)? {
            return Err(crate::cas::CasError::NotFound(*hash));
        }
    }
    Ok(())
}

/// Receive-only push. Lands inbound seals at `peers/<sender>/<timeline>`
/// rather than advancing any of the recipient's working timelines. The
/// recipient runs `ivaldi fuse peers/<sender>/<timeline>` to integrate
/// the push manually — this matches the explicit "user fuses manually"
/// model picked at design time.
///
/// Sender label resolution: if the connecting peer's pubkey has a
/// friendly name in `authorized_peers`, use that; otherwise use the first
/// 8 hex chars of the pubkey (sufficiently unique in practice for two
/// users sharing one repo).
fn serve_push(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    timeline: &str,
    sender: &str,
    on_land: &mut dyn FnMut(&mut crate::repo::Repo, &str),
) -> Result<(), P2pError> {
    // Sanitize the caller-supplied label so it can't escape the `peers/`
    // prefix. Callers choose how a peer is named — an allowlist entry, an
    // account, anything — but never where the push lands.
    let sender_clean: String = sender
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let landed_as = format!("peers/{}/{}", sender_clean, timeline);

    let (cas, seals_before) = {
        let repo = lock_repo(repo)?;
        (open_cas(&repo)?, repo.commit_count())
    };

    // Objects this transfer introduced, as opposed to ones the store
    // already held. Only these may be discarded if the push does not land.
    let mut introduced: BTreeSet<B3Hash> = BTreeSet::new();
    let mut lander = LeafLander::default();

    // Received in full with the repository unlocked, then landed in one step.
    let outcome =
        receive_push(repo, chan, &cas, &mut lander, &mut introduced).and_then(|received| {
            match received {
                Ok(push) => land_push(repo, &cas, &mut lander, push, &landed_as, on_land),
                Err(reason) => Ok(Err(reason)),
            }
        });

    // Every way out but landing — a rejection, a protocol error, or the peer
    // simply vanishing mid-transfer — cleans up here. A dropped connection is
    // the common case and the one an attacker controls.
    if !matches!(outcome, Ok(Ok(_))) {
        // Under the lock, and keeping whatever any seal made since this push
        // began refers to: someone else may have sealed the same content, and
        // their write will have found it already stored.
        let repo = lock_repo(repo)?;
        let sealed_since: Vec<B3Hash> = repo
            .verified_leaves()
            .skip(seals_before as usize)
            .map(|(_, leaf)| leaf.tree_root)
            .collect();
        discard_unreachable(&cas, &introduced, &sealed_since);
    }

    match outcome? {
        Ok(seals) => {
            eprintln!(
                "received push: {} new leaf(s) landed at {}",
                seals, landed_as
            );
            chan.send(&Message::PushAccepted { landed_as })
        }
        Err(reason) => chan.send(&Message::PushRejected { reason }),
    }
}

/// A push received in full and not yet landed.
struct ReceivedPush {
    leaves: Vec<WireLeaf>,
    head_b3_hex: String,
}

/// Read a push up to `PushDone`, storing its objects and holding its seals.
/// The inner error is a reason to give the sender for refusing it.
fn receive_push(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    cas: &crate::cas::FileCas,
    lander: &mut LeafLander,
    introduced: &mut BTreeSet<B3Hash>,
) -> Result<Result<ReceivedPush, String>, P2pError> {
    use crate::cas::Cas;

    let mut asm = BlobAssembler::default();
    let mut received: Vec<WireLeaf> = Vec::new();
    let mut leaf_bytes = 0usize;
    loop {
        match chan.recv()? {
            Message::PushInventory { leaves, objects } => {
                if leaves.len() > 128 || objects.len() > 1024 {
                    return Err(P2pError::Protocol(
                        "push inventory exceeds batch limit".into(),
                    ));
                }
                let mut missing_leaves = Vec::new();
                {
                    let repo = lock_repo(repo)?;
                    for wl in leaves {
                        if !lander.recognize(&repo, &wl)? {
                            missing_leaves.push(wl.sender_idx);
                        }
                    }
                }
                let mut missing_objects = Vec::new();
                for hex in objects {
                    let hash = B3Hash::from_hex(&hex).ok_or_else(|| {
                        P2pError::Protocol("invalid inventory object hash".into())
                    })?;
                    if !cas.has(hash).map_err(|e| P2pError::Io(e.to_string()))? {
                        missing_objects.push(hex);
                    }
                }
                chan.send(&Message::PushMissing {
                    leaves: missing_leaves,
                    objects: missing_objects,
                })?;
            }
            Message::BlobChunk {
                hash_hex,
                total_len,
                offset,
                data,
            } => match asm.feed(&hash_hex, total_len, offset, &data) {
                Ok(None) => {}
                Ok(Some(wb)) => introduced.extend(apply_blob(cas, &wb)?),
                Err(e) => return Ok(Err(e.to_string())),
            },
            Message::PushBundle { leaves, blobs } => {
                // Bytes are content-addressed, so duplicates are no-ops.
                for wb in blobs {
                    introduced.extend(apply_blob(cas, &wb)?);
                }
                leaf_bytes += leaves.iter().map(|wl| wl.canonical.len()).sum::<usize>();
                if leaf_bytes > MAX_PUSH_LEAF_BYTES {
                    return Ok(Err("push carries too many seals at once".into()));
                }
                received.extend(leaves);
            }
            Message::PushDone { head_b3_hex } => {
                if let Err(e) = asm.finish() {
                    return Ok(Err(e.to_string()));
                }
                return Ok(Ok(ReceivedPush {
                    leaves: received,
                    head_b3_hex,
                }));
            }
            Message::Error { message } => return Err(P2pError::Protocol(message)),
            other => return Ok(Err(format!("unexpected message during push: {:?}", other))),
        }
    }
}

/// Land a received push at `landed_as`, all of it or none. Returns how many
/// seals were new, or a reason to give the sender for refusing it.
fn land_push(
    repo: &Mutex<crate::repo::Repo>,
    cas: &crate::cas::FileCas,
    lander: &mut LeafLander,
    push: ReceivedPush,
    landed_as: &str,
    on_land: &mut dyn FnMut(&mut crate::repo::Repo, &str),
) -> Result<Result<usize, String>, P2pError> {
    let incomplete = |e: crate::cas::CasError| {
        format!(
            "push references objects that never arrived ({}) — \
             transfer truncated or peer misbehaving",
            e
        )
    };

    // The slow part, reading every tree and flushing the objects to disk,
    // needs no lock: nothing refers to them yet.
    let mut roots = Vec::with_capacity(push.leaves.len());
    for wl in &push.leaves {
        match crate::leaf::parse_leaf(&wl.canonical) {
            Ok(leaf) => roots.push(leaf.tree_root),
            Err(e) => return Ok(Err(format!("parse leaf: {}", e))),
        }
    }
    let objects = match tree_objects(cas, &roots) {
        Ok(objects) => objects,
        Err(e) => return Ok(Err(incomplete(e))),
    };
    cas.flush().map_err(|e| P2pError::Io(e.to_string()))?;

    let mut repo = lock_repo(repo)?;
    // Checked under the lock that lands them: another push being refused may
    // have discarded an object this one was told was already here.
    if let Err(e) = verify_objects_present(cas, &objects) {
        return Ok(Err(incomplete(e)));
    }
    // A bad parent reference must not poison the recipient's history.
    let fresh = match lander.stage(&repo, &push.leaves) {
        Ok(fresh) => fresh,
        Err(e) => return Ok(Err(e.to_string())),
    };
    // The sender's claimed tip must be a leaf that actually arrived —
    // otherwise a truncated push would be indistinguishable from a
    // complete one.
    let Some(tip) = lander.local_idx_for_wire_hash(&push.head_b3_hex) else {
        return Ok(Err(format!(
            "push tip {} never arrived — transfer truncated or peer misbehaving",
            push.head_b3_hex
        )));
    };

    let head = |repo: &crate::repo::Repo| {
        repo.get_timeline_head(landed_as)
            .map_err(|e| P2pError::Protocol(e.to_string()))
    };
    let before = head(&repo)?;
    let seals = fresh.len();
    if seals > 0 {
        repo.commit_batch_raw(fresh, landed_as)
            .map_err(|e| P2pError::Io(e.to_string()))?;
    }
    // Re-pushing an already-known chain lands zero new leaves, so point the
    // peers/ timeline at the (deduplicated) tip explicitly.
    if head(&repo)? != Some(tip) {
        repo.set_timeline_head(landed_as, tip)
            .map_err(|e| P2pError::Io(e.to_string()))?;
    }
    if before != Some(tip) {
        on_land(&mut repo, landed_as);
    }
    Ok(Ok(seals))
}

/// Translates wire leaves (whose `prev_idx`/`merge_idxs` are *sender-local*
/// MMR indices) into the recipient's index space before persisting.
///
/// Every parent must resolve through the explicit sender→local map built
/// from the leaves that arrived earlier in the same transfer; an unmapped
/// parent is a hard error, never a clamp — committing a guessed index would
/// silently graft the pushed chain onto unrelated local history.
#[derive(Default)]
struct LeafLander {
    known: Option<std::collections::BTreeMap<B3Hash, u64>>,
    /// sender-local index → recipient-local index.
    sender_to_local: std::collections::BTreeMap<u64, u64>,
    /// BLAKE3(wire canonical bytes) hex → recipient-local index. Used to
    /// check the sender's `Done`/`PushDone` tip claim against what actually
    /// arrived (the *landed* leaf hash differs once indices are rewritten).
    local_by_wire_hash: std::collections::BTreeMap<String, u64>,
    leaves_landed: usize,
}

impl LeafLander {
    fn known_index(&mut self, repo: &crate::repo::Repo, hash: B3Hash) -> Option<u64> {
        self.known
            .get_or_insert_with(|| {
                let mut known = std::collections::BTreeMap::new();
                for (idx, leaf) in repo.verified_leaves() {
                    known.entry(leaf.hash()).or_insert(idx);
                }
                known
            })
            .get(&hash)
            .copied()
    }

    fn recognize(&mut self, repo: &crate::repo::Repo, wl: &WireLeaf) -> Result<bool, P2pError> {
        if wl.sender_idx == u64::MAX || self.sender_to_local.contains_key(&wl.sender_idx) {
            return Err(P2pError::Protocol(
                "invalid or repeated inventory leaf index".into(),
            ));
        }
        let mut leaf = crate::leaf::parse_leaf(&wl.canonical)
            .map_err(|e| P2pError::Protocol(e.to_string()))?;
        let wire_hash = B3Hash::digest(&wl.canonical).to_hex();
        if leaf.has_parent() {
            let Some(&idx) = self.sender_to_local.get(&leaf.prev_idx) else {
                return Ok(false);
            };
            leaf.prev_idx = idx;
        }
        for parent in &mut leaf.merge_idxs {
            let Some(&idx) = self.sender_to_local.get(parent) else {
                return Ok(false);
            };
            *parent = idx;
        }
        if let Some(idx) = self.known_index(repo, leaf.hash()) {
            self.sender_to_local.insert(wl.sender_idx, idx);
            self.local_by_wire_hash.insert(wire_hash, idx);
            return Ok(true);
        }
        Ok(false)
    }

    /// Land one wire leaf on `timeline`: parse, rewrite parents through the
    /// sender→local map, deduplicate against leaves already in the MMR, and
    /// commit. Old-or-new per leaf (single store transaction inside
    /// `commit_raw`); an error leaves the repo at a valid prefix.
    fn land(
        &mut self,
        repo: &mut crate::repo::Repo,
        timeline: &str,
        wl: &WireLeaf,
    ) -> Result<(), P2pError> {
        let leaf = self.translate(wl)?;
        let hash = leaf.hash();
        let local_idx = if let Some(idx) = self.known_index(repo, hash) {
            idx
        } else {
            let result = repo
                .commit_raw(leaf, timeline)
                .map_err(|e| P2pError::Io(e.to_string()))?;
            self.leaves_landed += 1;
            result.index
        };
        self.record(wl, hash, local_idx);
        Ok(())
    }

    /// Work out how `leaves` land without writing anything: the ones not here
    /// yet, with their parents rewritten for `Repo::commit_batch_raw`, which
    /// must be the next thing to write to `repo`.
    fn stage(
        &mut self,
        repo: &crate::repo::Repo,
        leaves: &[WireLeaf],
    ) -> Result<Vec<crate::leaf::Leaf>, P2pError> {
        // Seals may have been made here since the sender's inventory was
        // answered; one landed twice would look like diverged history.
        self.known = None;
        let mut fresh = Vec::new();
        for wl in leaves {
            let leaf = self.translate(wl)?;
            let hash = leaf.hash();
            let local_idx = match self.known_index(repo, hash) {
                Some(idx) => idx,
                None => {
                    fresh.push(leaf);
                    repo.commit_count() + fresh.len() as u64 - 1
                }
            };
            self.record(wl, hash, local_idx);
        }
        Ok(fresh)
    }

    /// Parse a wire leaf and rewrite its parents into local indices.
    fn translate(&self, wl: &WireLeaf) -> Result<crate::leaf::Leaf, P2pError> {
        use crate::leaf::NO_PARENT;

        if wl.sender_idx == u64::MAX {
            return Err(P2pError::Protocol(
                "peer sent a leaf without its sender index (old protocol?) — refusing to guess \
                 its lineage; both peers must run a current ivaldi"
                    .into(),
            ));
        }
        let mut leaf = crate::leaf::parse_leaf(&wl.canonical)
            .map_err(|e| P2pError::Protocol(format!("parse leaf: {}", e)))?;
        if leaf.prev_idx != NO_PARENT {
            leaf.prev_idx = self.resolve_parent(leaf.prev_idx)?;
        }
        leaf.merge_idxs = leaf
            .merge_idxs
            .iter()
            .map(|&m| self.resolve_parent(m))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(leaf)
    }

    /// Remember that `wl`, hashing to `hash` once translated, is `local_idx`.
    fn record(&mut self, wl: &WireLeaf, hash: B3Hash, local_idx: u64) {
        self.known
            .as_mut()
            .expect("initialized history index")
            .insert(hash, local_idx);
        self.sender_to_local.insert(wl.sender_idx, local_idx);
        self.local_by_wire_hash
            .insert(B3Hash::digest(&wl.canonical).to_hex(), local_idx);
    }

    fn resolve_parent(&self, sender_idx: u64) -> Result<u64, P2pError> {
        self.sender_to_local
            .get(&sender_idx)
            .copied()
            .ok_or_else(|| {
                P2pError::Protocol(format!(
                    "leaf references parent at sender index {} which was never transferred — \
                     refusing to graft onto unrelated local history",
                    sender_idx
                ))
            })
    }

    /// The remote's hashes for the seals held here that its walk from the tip
    /// has to stop at: the tip itself, or known parents of unknown seals.
    fn frontier(&self, listed: &Received) -> Result<Vec<String>, P2pError> {
        let mut stops = BTreeSet::new();
        let mut hash_of = std::collections::BTreeMap::new();
        for wl in &listed.leaves {
            let known = self.sender_to_local.contains_key(&wl.sender_idx);
            let hash = B3Hash::digest(&wl.canonical).to_hex();
            if known && hash == listed.head_b3_hex {
                stops.insert(wl.sender_idx);
            }
            hash_of.insert(wl.sender_idx, hash);
            if !known {
                let leaf = crate::leaf::parse_leaf(&wl.canonical)
                    .map_err(|e| P2pError::Protocol(e.to_string()))?;
                stops.extend(
                    leaf.all_parents()
                        .into_iter()
                        .filter(|p| self.sender_to_local.contains_key(p)),
                );
            }
        }
        Ok(stops
            .iter()
            .filter_map(|idx| hash_of.get(idx).cloned())
            .collect())
    }

    fn local_idx_for_wire_hash(&self, wire_hash_hex: &str) -> Option<u64> {
        self.local_by_wire_hash.get(wire_hash_hex).copied()
    }
}

/// Head of `timeline`, or what to tell the client about why there is none.
fn wanted_head(repo: &crate::repo::Repo, timeline: &str) -> Result<Result<u64, String>, P2pError> {
    if let Some(head) = repo
        .get_timeline_head(timeline)
        .map_err(|e| P2pError::Protocol(e.to_string()))?
    {
        return Ok(Ok(head));
    }
    // Say so on the wire rather than dropping the connection. Bailing
    // here leaves the client reading a closed socket and reporting
    // "failed to fill whole buffer", which describes our behaviour
    // instead of their problem — and a freshly forged repository is
    // the most likely way to arrive here.
    let known = repo
        .list_timelines()
        .map_err(|e| P2pError::Protocol(e.to_string()))?;
    Ok(Err(if known.is_empty() {
        "this repository is empty — nothing has been sealed on it yet".to_string()
    } else {
        format!(
            "no timeline '{}' here; this repository has: {}",
            timeline,
            known
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }))
}

/// What a client asked for, read out of the repository so it can be sent
/// with the repository unlocked. Seals and their objects never change once
/// made, so it stays right however long sending takes.
struct Wanted {
    head_b3_hex: String,
    leaves: LeavesByIndex,
    /// The seals the client said it has, where the walk stopped.
    held: LeavesByIndex,
}

/// Look up `timeline` for a client, or `None` after telling it why not.
fn look_up(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    timeline: &str,
    have: &[String],
) -> Result<Option<Wanted>, P2pError> {
    let found = {
        let repo = lock_repo(repo)?;
        match wanted_head(&repo, timeline)? {
            Ok(head) => {
                let (leaves, held) =
                    reachable_leaves(&repo, head, &have.iter().cloned().collect())?;
                Ok(Wanted {
                    head_b3_hex: leaves
                        .get(&head)
                        .or_else(|| held.get(&head))
                        .ok_or_else(|| P2pError::Protocol("head leaf vanished".into()))?
                        .hash()
                        .to_hex(),
                    leaves,
                    held,
                })
            }
            Err(message) => Err(message),
        }
    };
    match found {
        Ok(wanted) => Ok(Some(wanted)),
        Err(message) => {
            chan.send(&Message::Error { message })?;
            Ok(None)
        }
    }
}

/// Leaves reachable from `head`, oldest first, not walking past any whose hash
/// is in `have`. The second value is the leaves the walk stopped at.
///
/// Ascending MMR index is a valid topological order (`commit_raw` enforces
/// parent < child index), so every parent precedes any leaf referencing it and
/// the receiver's sender→local remap can resolve parents as they arrive.
fn reachable_leaves(
    repo: &crate::repo::Repo,
    head: u64,
    have: &BTreeSet<String>,
) -> Result<(LeavesByIndex, LeavesByIndex), P2pError> {
    let mut wanted = LeavesByIndex::new();
    let mut held = LeavesByIndex::new();
    let mut queue = vec![head];
    while let Some(idx) = queue.pop() {
        if wanted.contains_key(&idx) || held.contains_key(&idx) {
            continue;
        }
        let leaf = repo
            .get_leaf(idx)
            .map_err(|e| P2pError::Protocol(e.to_string()))?
            .ok_or_else(|| P2pError::Protocol(format!("leaf {} vanished", idx)))?;
        if have.contains(&leaf.hash().to_hex()) {
            held.insert(idx, leaf);
        } else {
            queue.extend(leaf.all_parents());
            wanted.insert(idx, leaf);
        }
    }
    Ok((wanted, held))
}

type LeavesByIndex = std::collections::BTreeMap<u64, crate::leaf::Leaf>;

/// Send the wanted seals in bounded bundles, then `Done` naming the tip.
fn send_leaves_and_done(chan: &mut dyn MessageChannel, wanted: &Wanted) -> Result<(), P2pError> {
    let wire: Vec<WireLeaf> = wanted
        .leaves
        .iter()
        .map(|(&idx, leaf)| WireLeaf {
            canonical: leaf.canonical_bytes(),
            sender_idx: idx,
        })
        .collect();
    for batch in wire.chunks(1024) {
        chan.send(&Message::Bundle {
            leaves: batch.to_vec(),
            blobs: Vec::new(),
        })?;
    }
    chan.send(&Message::Done {
        head_b3_hex: wanted.head_b3_hex.clone(),
    })
}

fn serve_list_seals(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    timeline: &str,
) -> Result<(), P2pError> {
    match look_up(repo, chan, timeline, &[])? {
        Some(wanted) => send_leaves_and_done(chan, &wanted),
        None => Ok(()),
    }
}

fn serve_want(
    repo: &Mutex<crate::repo::Repo>,
    chan: &mut dyn MessageChannel,
    timeline: &str,
    have: &[String],
) -> Result<(), P2pError> {
    let Some(wanted) = look_up(repo, chan, timeline, have)? else {
        return Ok(());
    };

    use crate::fsmerkle::FsStore;
    let cas = open_cas(&*lock_repo(repo)?)?;
    let store = FsStore::new(&cas);

    // We need to ship every CAS object the receiver will need to
    // materialize: blobs *and* tree-node bytes (addressed by their own
    // hash). Both go through the same `WireBlob` channel — they're just
    // hash → bytes pairs from CAS's point of view.
    let collect = |leaves: &LeavesByIndex| -> Result<BTreeSet<B3Hash>, P2pError> {
        let mut objects = BTreeSet::new();
        let mut seen_trees = BTreeSet::new();
        for leaf in leaves.values() {
            collect_objects_from_tree(&store, leaf.tree_root, &mut seen_trees, &mut objects)
                .map_err(|e| P2pError::Protocol(e.to_string()))?;
        }
        Ok(objects)
    };
    // A client that has a seal has its files, so one new seal costs the files
    // it changed, not the whole tree.
    let held_objects = collect(&wanted.held)?;
    let mut objects = collect(&wanted.leaves)?;
    objects.retain(|hash| !held_objects.contains(hash));

    // Objects first, then leaves: the receiver lands each leaf durably as it
    // arrives, so every tree/blob a leaf references must already be present.
    send_objects(chan, &cas, &objects, false)?;
    send_leaves_and_done(chan, &wanted)
}

/// Collect every CAS object hash reachable from `tree_hash` — blob hashes
/// (`NodeKind::Blob` entries, plus every node of a chunked file's tree) and
/// the tree-node hashes themselves. The receiver needs all of them to be
/// able to load and materialize the tree.
fn collect_objects_from_tree(
    store: &crate::fsmerkle::FsStore<'_>,
    tree_hash: B3Hash,
    seen_trees: &mut BTreeSet<B3Hash>,
    out: &mut BTreeSet<B3Hash>,
) -> Result<(), crate::fsmerkle::FsMerkleError> {
    if !seen_trees.insert(tree_hash) {
        return Ok(());
    }
    let data = store
        .cas()
        .get(tree_hash)
        .map_err(crate::fsmerkle::FsMerkleError::from)?;
    let entries = if crate::hamt::is_hamt_node(&data) {
        // HAMT directory: interior node hashes are referenced only by other
        // HAMT nodes, never by a directory entry — they must be shipped
        // explicitly or the receiver cannot load the directory.
        let (nodes, entries) = crate::hamt::HamtStore::new(store.cas())
            .nodes_and_entries(tree_hash)
            .map_err(crate::fsmerkle::FsMerkleError::from)?;
        out.extend(nodes);
        entries
    } else {
        out.insert(tree_hash); // ship the tree-node bytes too
        crate::fsmerkle::parse_tree(&data)?.entries
    };
    for entry in &entries {
        match entry.kind {
            crate::fsmerkle::NodeKind::Blob => {
                // A chunked file's leaves and interior nodes are named only
                // by its root, like HAMT interiors — ship them explicitly.
                out.extend(store.blob_objects(entry.hash)?);
            }
            crate::fsmerkle::NodeKind::Tree => {
                collect_objects_from_tree(store, entry.hash, seen_trees, out)?;
            }
        }
    }
    Ok(())
}

// =====================================================================
// Client side
// =====================================================================

/// `ivaldi download ivaldi://host[:port][/timeline]`.
pub fn fetch_into(
    url: &PeerUrl,
    target_dir: &Path,
    identity: &Identity,
) -> Result<FetchSummary, P2pError> {
    fetch_into_with_policy(
        url,
        target_dir,
        identity,
        crate::known_peers::TofuPolicy::Prompt,
    )
}

/// Fetch with explicit TOFU policy. Used by `cmd_download` to honour
/// `--accept-new-peer` / `--strict-peer` flags.
pub fn fetch_into_with_policy(
    url: &PeerUrl,
    target_dir: &Path,
    identity: &Identity,
    tofu: crate::known_peers::TofuPolicy,
) -> Result<FetchSummary, P2pError> {
    if target_dir.exists()
        && target_dir
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    {
        return Err(P2pError::Io(format!(
            "directory '{}' already exists and is not empty",
            target_dir.display()
        )));
    }
    let created_target = !target_dir.exists();
    std::fs::create_dir_all(target_dir).map_err(P2pError::from)?;

    // Run the whole fetch in a closure so any failure (truncated stream,
    // bad parent reference, missing objects) removes the half-forged target
    // instead of stranding a repo that trips the "already exists and is not
    // empty" guard on retry. Mirrors sync::download_with_fetch.
    let result = fetch_into_created_target(url, target_dir, identity, tofu);
    if result.is_err() && created_target {
        let _ = std::fs::remove_dir_all(target_dir);
    }
    result
}

fn fetch_into_created_target(
    url: &PeerUrl,
    target_dir: &Path,
    identity: &Identity,
    tofu: crate::known_peers::TofuPolicy,
) -> Result<FetchSummary, P2pError> {
    let mut session = Session::connect(url, identity, tofu)?;
    eprintln!("connected to {}", hex::encode(session.chan.remote_static));

    // Decide which timeline to fetch. If the URL pinned one, use it; else
    // ask the server, taking `main` if it is there.
    let timeline = match url.timeline.clone() {
        Some(t) => t,
        None => {
            let names = session.timelines()?;
            names
                .iter()
                .find(|n| *n == "main")
                .or_else(|| names.first())
                .cloned()
                .ok_or_else(|| P2pError::Protocol("server has no timelines".into()))?
        }
    };

    let mut chan = session.chan;
    chan.send(&Message::WantTimeline {
        timeline: timeline.clone(),
        have: Vec::new(),
    })?;

    crate::forge::forge(target_dir).map_err(|e| P2pError::Io(e.to_string()))?;
    let mut repo = crate::repo::Repo::open(target_dir).map_err(|e| P2pError::Io(e.to_string()))?;

    let cas = crate::cas::FileCas::new(target_dir.join(".ivaldi/objects"))
        .map_err(|e| P2pError::Io(e.to_string()))?;

    let mut lander = LeafLander::default();
    let mut asm = BlobAssembler::default();
    let mut blobs_imported = 0usize;
    let head_b3_hex: String = loop {
        match chan.recv()? {
            Message::BlobChunk {
                hash_hex,
                total_len,
                offset,
                data,
            } => {
                if let Some(wb) = asm.feed(&hash_hex, total_len, offset, &data)? {
                    let _ = apply_blob(&cas, &wb)?;
                    blobs_imported += 1;
                }
            }
            Message::Bundle { leaves, blobs } => {
                for wl in leaves {
                    lander.land(&mut repo, &timeline, &wl)?;
                }
                for wb in blobs {
                    let _ = apply_blob(&cas, &wb)?;
                    blobs_imported += 1;
                }
            }
            Message::Done { head_b3_hex: head } => {
                asm.finish()?;
                break head;
            }
            Message::Error { message } => return Err(P2pError::Protocol(message)),
            other => {
                return Err(P2pError::Protocol(format!(
                    "unexpected message: {:?}",
                    other
                )));
            }
        }
    };
    chan.shutdown();
    let leaves_imported = lander.leaves_landed;

    // The server's claimed tip must correspond to a leaf that actually
    // arrived AND be the timeline head we landed — otherwise the stream was
    // truncated or reordered and the clone would silently be missing seals.
    let claimed_idx = lander
        .local_idx_for_wire_hash(&head_b3_hex)
        .ok_or_else(|| {
            P2pError::Protocol(format!(
                "server reported tip {} but that leaf never arrived — transfer truncated",
                head_b3_hex
            ))
        })?;
    let head_idx = repo
        .get_timeline_head(&timeline)
        .map_err(|e| P2pError::Io(e.to_string()))?
        .ok_or_else(|| P2pError::Protocol("no leaves imported".into()))?;
    if head_idx != claimed_idx {
        return Err(P2pError::Protocol(format!(
            "imported head (leaf {}) does not match the tip the server reported (leaf {})",
            head_idx, claimed_idx
        )));
    }

    // Materialize the working tree from the imported head.
    let head_leaf = repo
        .get_leaf(head_idx)
        .map_err(|e| P2pError::Io(e.to_string()))?
        .ok_or_else(|| P2pError::Protocol("imported head leaf missing".into()))?;
    let workspace = crate::workspace::Workspace::new(&cas, target_dir, target_dir.join(".ivaldi"));
    workspace
        .materialize(head_leaf.tree_root)
        .map_err(|e| P2pError::Io(e.to_string()))?;
    crate::forge::write_head(
        &target_dir.join(".ivaldi"),
        &crate::forge::HeadRef::Timeline(timeline.clone()),
    )
    .map_err(|e| P2pError::Io(e.to_string()))?;

    Ok(FetchSummary {
        timeline,
        leaves_imported,
        blobs_imported,
        head_b3_hex,
    })
}

/// A client's connection to one repository on a peer or hub.
///
/// The host holds that repository for as long as this lives, so drop it before
/// waiting on a person.
pub struct Session {
    chan: Channel,
}

/// A remote timeline whose seals are now all in the local repository.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// Local index of the remote timeline's tip.
    pub tip: u64,
    /// The tip's hash as the remote knows it. The local seal's hash differs
    /// when its parents sit at other indices here.
    pub remote_tip: String,
    pub seals_landed: usize,
    pub seals_known: usize,
    pub objects_received: usize,
}

/// A whole number of seals received from the remote, before any has landed.
struct Received {
    leaves: Vec<WireLeaf>,
    objects: usize,
    head_b3_hex: String,
}

impl Session {
    pub fn connect(
        url: &PeerUrl,
        identity: &Identity,
        tofu: crate::known_peers::TofuPolicy,
    ) -> Result<Self, P2pError> {
        let chan = Channel::connect_as(
            url.socket_addr(),
            identity,
            url.repo.as_deref().unwrap_or(""),
            url.owner.as_deref().unwrap_or(""),
        )?;
        enforce_tofu(url, &chan.remote_static, tofu)?;
        Ok(Self { chan })
    }

    /// Whether the remote can list seals without sending their contents.
    pub fn lists_seals(&self) -> bool {
        self.chan
            .remote_features
            .iter()
            .any(|f| f == crate::p2p_proto::FEATURE_LIST_SEALS)
    }

    /// Send a request. A host that refused this connection has already said
    /// why and hung up, so when sending fails look for that explanation.
    fn request(&mut self, msg: &Message) -> Result<(), P2pError> {
        self.chan.send(msg).map_err(|e| match self.chan.recv() {
            Ok(Message::Error { message }) => P2pError::Protocol(message),
            _ => e,
        })
    }

    /// The remote's timelines, without the `peers/` refs inbound pushes land
    /// on: those are the host's bookkeeping, not timelines people work on.
    pub fn timelines(&mut self) -> Result<Vec<String>, P2pError> {
        self.request(&Message::ListTimelines)?;
        match self.chan.recv()? {
            Message::Timelines { mut names } => {
                names.retain(|n| !n.starts_with("peers/"));
                Ok(names)
            }
            Message::Error { message } => Err(P2pError::Protocol(message)),
            other => Err(P2pError::Protocol(format!(
                "unexpected response to ListTimelines: {:?}",
                other
            ))),
        }
    }

    /// Read `Bundle`s up to `Done`, storing objects in `cas` as they come.
    fn receive(&mut self, cas: &crate::cas::FileCas) -> Result<Received, P2pError> {
        let mut asm = BlobAssembler::default();
        let mut leaves = Vec::new();
        let mut objects = 0;
        loop {
            match self.chan.recv()? {
                Message::BlobChunk {
                    hash_hex,
                    total_len,
                    offset,
                    data,
                } => {
                    if let Some(wb) = asm.feed(&hash_hex, total_len, offset, &data)? {
                        apply_blob(cas, &wb)?;
                        objects += 1;
                    }
                }
                Message::Bundle {
                    leaves: batch,
                    blobs,
                } => {
                    leaves.extend(batch);
                    objects += blobs.len();
                    for wb in blobs {
                        apply_blob(cas, &wb)?;
                    }
                }
                Message::Done { head_b3_hex } => {
                    asm.finish()?;
                    return Ok(Received {
                        leaves,
                        objects,
                        head_b3_hex,
                    });
                }
                Message::Error { message } => return Err(P2pError::Protocol(message)),
                other => {
                    return Err(P2pError::Protocol(format!(
                        "unexpected message: {:?}",
                        other
                    )));
                }
            }
        }
    }

    /// Match the seals of remote `timeline` against the local ones. Returns
    /// the remote's listing and a lander that knows which of them are here.
    fn list_seals(
        &mut self,
        repo: &crate::repo::Repo,
        cas: &crate::cas::FileCas,
        timeline: &str,
    ) -> Result<(Received, LeafLander), P2pError> {
        self.request(&Message::ListSeals {
            timeline: timeline.to_string(),
        })?;
        let listed = self.receive(cas)?;
        let mut lander = LeafLander::default();
        for wl in &listed.leaves {
            lander.recognize(repo, wl)?;
        }
        Ok((listed, lander))
    }

    /// Local index of remote `timeline`'s tip, or `None` if that seal is not
    /// here. Transfers no contents; needs [`lists_seals`](Self::lists_seals).
    pub fn find_tip(
        &mut self,
        repo: &crate::repo::Repo,
        timeline: &str,
    ) -> Result<Option<u64>, P2pError> {
        let cas = open_cas(repo)?;
        let (listed, lander) = self.list_seals(repo, &cas, timeline)?;
        Ok(lander.local_idx_for_wire_hash(&listed.head_b3_hex))
    }

    /// Bring every seal of remote `timeline` into `repo` and point the local
    /// timeline `onto` at its tip. `onto` moves unconditionally, so pass a
    /// scratch name unless it does not exist yet.
    ///
    /// Seals land only once all their contents have arrived, and against a
    /// remote that can list seals only the missing ones are transferred.
    pub fn fetch(
        &mut self,
        repo: &mut crate::repo::Repo,
        timeline: &str,
        onto: &str,
    ) -> Result<Fetched, P2pError> {
        let cas = open_cas(repo)?;
        let (mut lander, have) = if self.lists_seals() {
            let (listed, lander) = self.list_seals(repo, &cas, timeline)?;
            let have = lander.frontier(&listed)?;
            (lander, have)
        } else {
            (LeafLander::default(), Vec::new())
        };
        self.request(&Message::WantTimeline {
            timeline: timeline.to_string(),
            have,
        })?;
        let received = self.receive(&cas)?;

        let roots = received
            .leaves
            .iter()
            .map(|wl| crate::leaf::parse_leaf(&wl.canonical).map(|leaf| leaf.tree_root))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| P2pError::Protocol(format!("parse leaf: {}", e)))?;
        verify_trees_present(&cas, &roots).map_err(|e| {
            P2pError::Protocol(format!(
                "the remote's seals reference files that never arrived ({e})"
            ))
        })?;
        cas.flush().map_err(|e| P2pError::Io(e.to_string()))?;

        for wl in &received.leaves {
            lander.land(repo, onto, wl)?;
        }
        let tip = lander
            .local_idx_for_wire_hash(&received.head_b3_hex)
            .ok_or_else(|| {
                P2pError::Protocol(format!(
                    "server reported tip {} but that leaf never arrived — transfer truncated",
                    received.head_b3_hex
                ))
            })?;
        repo.set_timeline_head(onto, tip)
            .map_err(|e| P2pError::Io(e.to_string()))?;
        Ok(Fetched {
            tip,
            remote_tip: received.head_b3_hex,
            seals_landed: lander.leaves_landed,
            seals_known: lander.sender_to_local.len() - lander.leaves_landed,
            objects_received: received.objects,
        })
    }
}

fn open_cas(repo: &crate::repo::Repo) -> Result<crate::cas::FileCas, P2pError> {
    crate::cas::FileCas::new(repo.ivaldi_dir.join("objects"))
        .map_err(|e| P2pError::Io(e.to_string()))
}

/// Apply the TOFU policy after a successful Noise handshake. On `Match`
/// returns Ok. On `Mismatch` always errors (never silently overwrites a
/// known pubkey). On `Unknown` the policy decides:
///
/// - `Prompt`: print fingerprint, ask y/N on stdin, save on yes.
/// - `AcceptAll`: save and proceed silently.
/// - `StrictKnown`: refuse with a clear error.
fn enforce_tofu(
    url: &PeerUrl,
    remote: &[u8; crate::identity::KEY_LEN],
    policy: crate::known_peers::TofuPolicy,
) -> Result<(), P2pError> {
    use crate::known_peers::{Known, KnownPeers, TofuPolicy, fingerprint};

    let Some(store) = KnownPeers::default_for_user() else {
        // No HOME — fall through without TOFU. Identity files won't have
        // worked either; treat as "skipped" rather than fatal.
        crate::logging::warn("no $HOME — skipping TOFU check; consider setting IVALDI_KNOWN_PEERS");
        return Ok(());
    };

    match store
        .lookup(&url.host, url.port, remote)
        .map_err(|e| P2pError::Protocol(format!("known_peers: {}", e)))?
    {
        Known::Match => Ok(()),
        Known::Mismatch { stored } => Err(P2pError::Protocol(format!(
            "REFUSING TO CONNECT: server pubkey for {}:{} changed.\n  expected (known): {}\n  remote sent:      {}\nIf this is intentional, run `ivaldi peer known forget {}:{}` first.",
            url.host,
            url.port,
            fingerprint(&stored),
            fingerprint(remote),
            url.host,
            url.port,
        ))),
        Known::Unknown => match policy {
            TofuPolicy::AcceptAll => {
                store
                    .record(&url.host, url.port, remote)
                    .map_err(|e| P2pError::Protocol(format!("known_peers: {}", e)))?;
                Ok(())
            }
            TofuPolicy::StrictKnown => Err(P2pError::Protocol(format!(
                "unknown peer {}:{} (--strict-peer): pubkey {} not in known_peers",
                url.host,
                url.port,
                fingerprint(remote),
            ))),
            TofuPolicy::Prompt => {
                eprintln!("First connection to {}:{}.", url.host, url.port);
                eprintln!("  pubkey fingerprint: {}", fingerprint(remote));
                eprint!("Trust this peer? [y/N] ");
                use std::io::Write;
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|e| P2pError::Io(e.to_string()))?;
                if line.trim().eq_ignore_ascii_case("y") || line.trim().eq_ignore_ascii_case("yes")
                {
                    store
                        .record(&url.host, url.port, remote)
                        .map_err(|e| P2pError::Protocol(format!("known_peers: {}", e)))?;
                    eprintln!("Saved.");
                    Ok(())
                } else {
                    Err(P2pError::Protocol("user declined to trust peer".into()))
                }
            }
        },
    }
}

/// Store one wire object, returning its hash only if the store did not
/// already hold it. Callers landing an inbound push use that to tell content
/// this transfer introduced from content that was already here — the former
/// can be discarded if the push is refused, the latter never can.
fn apply_blob(cas: &crate::cas::FileCas, wb: &WireBlob) -> Result<Option<B3Hash>, P2pError> {
    use crate::cas::Cas;
    let raw = hex::decode(&wb.hash_hex)
        .map_err(|e| P2pError::Protocol(format!("blob hash hex: {}", e)))?;
    let hash = B3Hash::from_slice(&raw)
        .ok_or_else(|| P2pError::Protocol("blob hash wrong length".into()))?;
    let existed = cas
        .has(hash)
        .map_err(|e| P2pError::Io(format!("cas has: {}", e)))?;
    cas.put(hash, &wb.data)
        .map_err(|e| P2pError::Io(format!("cas put: {}", e)))?;
    Ok((!existed).then_some(hash))
}

/// Remove objects an unaccepted push introduced and nothing will reference.
///
/// Two rules keep this from destroying live content:
///
/// 1. Only objects that did **not** exist before this push are candidates, so
///    content shared with existing history is never touched.
/// 2. Anything reachable from `landed_roots`, the seals made since the push
///    began, is kept. Whoever made them may have found these objects already
///    stored; stripping them would manufacture exactly the unmaterializable
///    history `verify_trees_present` exists to refuse.
///
/// The walk is best-effort. A tree node that never arrived cannot be read, so
/// its subtree is unknown — blobs reachable only that way are discarded. That
/// is safe: no intact tree reaches them, and the leaf that named them is
/// already unmaterializable.
fn discard_unreachable(
    cas: &crate::cas::FileCas,
    introduced: &BTreeSet<B3Hash>,
    landed_roots: &[B3Hash],
) {
    if introduced.is_empty() {
        return;
    }
    let store = crate::fsmerkle::FsStore::new(cas);
    let mut seen_trees: BTreeSet<B3Hash> = BTreeSet::new();
    let mut reachable: BTreeSet<B3Hash> = BTreeSet::new();
    for root in landed_roots {
        let _ = collect_objects_from_tree(&store, *root, &mut seen_trees, &mut reachable);
    }

    let mut discarded = 0usize;
    for hash in introduced {
        if reachable.contains(hash) {
            continue;
        }
        if cas.remove(*hash).unwrap_or(false) {
            discarded += 1;
        }
    }
    if discarded > 0 {
        crate::logging::warn(&format!(
            "discarded {} object(s) introduced by a push that was not accepted",
            discarded
        ));
    }
}

/// Ship every object in `hashes`: small objects batched into size-bounded
/// bundles, large ones streamed as [`Message::BlobChunk`] slices. Callers
/// send objects BEFORE the leaves that reference them, so an interrupted
/// transfer can never land a durable leaf whose tree bytes never arrived.
/// Returns the number of objects sent.
fn send_objects(
    chan: &mut dyn MessageChannel,
    cas: &crate::cas::FileCas,
    hashes: &BTreeSet<B3Hash>,
    push: bool,
) -> Result<usize, P2pError> {
    use crate::cas::Cas;

    fn flush(
        chan: &mut dyn MessageChannel,
        batch: &mut Vec<WireBlob>,
        push: bool,
    ) -> Result<(), P2pError> {
        if batch.is_empty() {
            return Ok(());
        }
        let blobs = std::mem::take(batch);
        chan.send(&if push {
            Message::PushBundle {
                leaves: Vec::new(),
                blobs,
            }
        } else {
            Message::Bundle {
                leaves: Vec::new(),
                blobs,
            }
        })
    }

    let mut sent = 0usize;
    let mut batch: Vec<WireBlob> = Vec::new();
    let mut batch_bytes = 0usize;
    for &hash in hashes {
        let bytes = cas
            .get(hash)
            .map_err(|e| P2pError::Protocol(format!("cas read: {}", e)))?;
        sent += 1;
        if bytes.len() > INLINE_BLOB_MAX {
            send_blob_chunks(chan, &hex::encode(hash.as_bytes()), &bytes)?;
            continue;
        }
        batch_bytes += bytes.len();
        batch.push(WireBlob {
            hash_hex: hex::encode(hash.as_bytes()),
            data: bytes,
        });
        if batch.len() >= 64 || batch_bytes >= 4 * 1024 * 1024 {
            flush(chan, &mut batch, push)?;
            batch_bytes = 0;
        }
    }
    flush(chan, &mut batch, push)?;
    Ok(sent)
}

/// Send one CAS object: small objects are batched inline into bundles by the
/// caller; large ones are streamed here as bounded [`Message::BlobChunk`]
/// slices so no single frame approaches `MAX_FRAME`.
fn send_blob_chunks(
    chan: &mut dyn MessageChannel,
    hash_hex: &str,
    data: &[u8],
) -> Result<(), P2pError> {
    let total_len = data.len() as u64;
    let mut offset = 0usize;
    while offset < data.len() {
        let take = (data.len() - offset).min(BLOB_CHUNK_DATA);
        chan.send(&Message::BlobChunk {
            hash_hex: hash_hex.to_string(),
            total_len,
            offset: offset as u64,
            data: data[offset..offset + take].to_vec(),
        })?;
        offset += take;
    }
    Ok(())
}

/// Reassembles one chunk-streamed object at a time from an untrusted peer.
///
/// Enforced before any byte becomes visible: a hard size cap, chunk
/// contiguity (no gaps, overlaps, or interleaved objects), the declared
/// total length, and finally the BLAKE3 of the assembled bytes. `feed`
/// returns the completed object once its last chunk arrives.
#[derive(Default)]
struct BlobAssembler {
    current: Option<(String, u64, Vec<u8>)>,
}

impl BlobAssembler {
    fn feed(
        &mut self,
        hash_hex: &str,
        total_len: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<Option<WireBlob>, P2pError> {
        if total_len == 0 || total_len > MAX_WIRE_BLOB {
            return Err(P2pError::Protocol(format!(
                "peer declared a {} byte object; ivaldi:// allows 1..={} bytes per object",
                total_len, MAX_WIRE_BLOB
            )));
        }
        if data.is_empty() || data.len() as u64 > total_len {
            return Err(P2pError::Protocol(
                "object chunk is empty or larger than its declared object".into(),
            ));
        }

        let (cur_hash, cur_total, buf) = match &mut self.current {
            None => {
                if offset != 0 {
                    return Err(P2pError::Protocol(format!(
                        "first chunk of object {} starts at offset {}, expected 0",
                        hash_hex, offset
                    )));
                }
                // Grown chunk-by-chunk (each bounded by MAX_FRAME) rather
                // than pre-allocating the peer-declared total.
                self.current = Some((hash_hex.to_string(), total_len, Vec::new()));
                let cur = self.current.as_mut().expect("just set");
                (&cur.0, cur.1, &mut cur.2)
            }
            Some((h, t, buf)) => {
                if h != hash_hex || *t != total_len {
                    return Err(P2pError::Protocol(format!(
                        "chunk of object {} interleaved with unfinished object {}",
                        hash_hex, h
                    )));
                }
                (&*h, *t, buf)
            }
        };

        if offset != buf.len() as u64 {
            return Err(P2pError::Protocol(format!(
                "non-contiguous chunk for object {}: offset {}, expected {}",
                cur_hash,
                offset,
                buf.len()
            )));
        }
        if buf.len() as u64 + data.len() as u64 > cur_total {
            return Err(P2pError::Protocol(format!(
                "chunks for object {} exceed the declared {} bytes",
                cur_hash, cur_total
            )));
        }
        buf.extend_from_slice(data);

        if (buf.len() as u64) < cur_total {
            return Ok(None);
        }
        let (hash_hex, _, data) = self.current.take().expect("assembly in progress");
        let claimed = hex::decode(&hash_hex)
            .ok()
            .and_then(|raw| B3Hash::from_slice(&raw))
            .ok_or_else(|| P2pError::Protocol("chunked object hash is not a BLAKE3 hex".into()))?;
        let actual = B3Hash::digest(&data);
        if actual != claimed {
            return Err(P2pError::Protocol(format!(
                "chunked object hash mismatch: declared {}, got {}",
                hash_hex,
                hex::encode(actual.as_bytes())
            )));
        }
        Ok(Some(WireBlob { hash_hex, data }))
    }

    /// A transfer phase ended (Done/PushDone): any half-assembled object
    /// means the stream was truncated mid-object.
    fn finish(&mut self) -> Result<(), P2pError> {
        match self.current.take() {
            None => Ok(()),
            Some((h, t, buf)) => Err(P2pError::Protocol(format!(
                "stream ended mid-object: {} arrived {}/{} bytes",
                h,
                buf.len(),
                t
            ))),
        }
    }
}

/// Result of a successful fetch.
#[derive(Debug, Clone)]
pub struct FetchSummary {
    pub timeline: String,
    pub leaves_imported: usize,
    pub blobs_imported: usize,
    pub head_b3_hex: String,
}

/// Result of a successful push.
#[derive(Debug, Clone)]
pub struct PushSummary {
    pub landed_as: String,
    pub leaves_sent: usize,
    pub objects_sent: usize,
}

/// `ivaldi upload ivaldi://host[:port]` — push the given timeline of `repo`
/// to a peer's `serve`. The peer lands the push at
/// `peers/<sender>/<timeline>`; the peer fuses manually from there.
pub fn push_to(
    url: &PeerUrl,
    repo: &mut crate::repo::Repo,
    identity: &Identity,
    timeline: &str,
    tofu: crate::known_peers::TofuPolicy,
) -> Result<PushSummary, P2pError> {
    use std::collections::BTreeSet;

    let head_idx = repo
        .get_timeline_head(timeline)
        .map_err(|e| P2pError::Io(e.to_string()))?
        .ok_or_else(|| P2pError::Protocol(format!("local timeline '{}' has no head", timeline)))?;

    let mut chan = Session::connect(url, identity, tofu)?.chan;

    chan.send(&Message::PushStart {
        timeline: timeline.to_string(),
    })?;

    // Walk back along prev_idx + merge_idxs to collect the leaves to send,
    // then walk each leaf's tree for the object set.
    let mut leaf_indices: Vec<u64> = Vec::new();
    let mut visited: BTreeSet<u64> = BTreeSet::new();
    let mut q: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    q.push_back(head_idx);
    while let Some(idx) = q.pop_front() {
        if !visited.insert(idx) {
            continue;
        }
        let leaf = match repo
            .get_leaf(idx)
            .map_err(|e| P2pError::Io(e.to_string()))?
        {
            Some(l) => l,
            None => continue,
        };
        leaf_indices.push(idx);
        for p in leaf.all_parents() {
            q.push_back(p);
        }
    }

    use crate::cas::FileCas;
    use crate::fsmerkle::FsStore;
    let cas =
        FileCas::new(repo.ivaldi_dir.join("objects")).map_err(|e| P2pError::Io(e.to_string()))?;
    let store = FsStore::new(&cas);

    let mut object_hashes: BTreeSet<crate::hash::B3Hash> = BTreeSet::new();
    let mut tree_visited: BTreeSet<crate::hash::B3Hash> = BTreeSet::new();
    for &idx in &leaf_indices {
        if let Some(leaf) = repo
            .get_leaf(idx)
            .map_err(|e| P2pError::Io(e.to_string()))?
        {
            collect_objects_from_tree(
                &store,
                leaf.tree_root,
                &mut tree_visited,
                &mut object_hashes,
            )
            .map_err(|e| P2pError::Protocol(e.to_string()))?;
        }
    }

    // Materialize leaves oldest-first (ascending MMR index is a valid
    // topological order) so the receiver can remap parent indices as leaves
    // arrive.
    leaf_indices.sort_unstable();
    let mut wire_leaves: Vec<WireLeaf> = Vec::new();
    for &idx in leaf_indices.iter() {
        let leaf = repo
            .get_leaf(idx)
            .map_err(|e| P2pError::Io(e.to_string()))?
            .ok_or_else(|| P2pError::Protocol(format!("leaf {} vanished", idx)))?;
        wire_leaves.push(WireLeaf {
            canonical: leaf.canonical_bytes(),
            sender_idx: idx,
        });
    }

    let head_leaf = repo
        .get_leaf(head_idx)
        .map_err(|e| P2pError::Io(e.to_string()))?
        .ok_or_else(|| P2pError::Protocol("head leaf vanished".into()))?;
    let head_b3_hex = hex::encode(head_leaf.hash().as_bytes());

    // Objects first, then leaves: the server lands each leaf durably as it
    // arrives, so every tree/blob a leaf references must already be present —
    // an interrupted push then always leaves a valid, verifiable prefix.
    let mut needed_leaves = BTreeSet::new();
    for batch in wire_leaves.chunks(128) {
        chan.send(&Message::PushInventory {
            leaves: batch.to_vec(),
            objects: Vec::new(),
        })?;
        match chan.recv()? {
            Message::PushMissing { leaves, objects } if objects.is_empty() => {
                for idx in leaves {
                    if !batch.iter().any(|leaf| leaf.sender_idx == idx) {
                        return Err(P2pError::Protocol(
                            "peer requested an unoffered leaf".into(),
                        ));
                    }
                    needed_leaves.insert(idx);
                }
            }
            Message::Error { message } => return Err(P2pError::Protocol(message)),
            other => {
                return Err(P2pError::Protocol(format!(
                    "expected push inventory reply, got {other:?}"
                )));
            }
        }
    }
    let hashes: Vec<_> = object_hashes.iter().copied().collect();
    let mut missing_objects = BTreeSet::new();
    for batch in hashes.chunks(1024) {
        chan.send(&Message::PushInventory {
            leaves: Vec::new(),
            objects: batch.iter().map(|h| h.to_hex()).collect(),
        })?;
        match chan.recv()? {
            Message::PushMissing { leaves, objects } if leaves.is_empty() => {
                for hex in objects {
                    let hash = B3Hash::from_hex(&hex)
                        .ok_or_else(|| P2pError::Protocol("invalid requested hash".into()))?;
                    if !batch.contains(&hash) {
                        return Err(P2pError::Protocol(
                            "peer requested an unoffered object".into(),
                        ));
                    }
                    missing_objects.insert(hash);
                }
            }
            Message::Error { message } => return Err(P2pError::Protocol(message)),
            other => {
                return Err(P2pError::Protocol(format!(
                    "expected push inventory reply, got {other:?}"
                )));
            }
        }
    }
    let objects_sent = send_objects(&mut chan, &cas, &missing_objects, true)?;
    wire_leaves.retain(|wl| needed_leaves.contains(&wl.sender_idx));
    let leaves_sent = wire_leaves.len();
    for batch in wire_leaves.chunks(128) {
        chan.send(&Message::PushBundle {
            leaves: batch.to_vec(),
            blobs: Vec::new(),
        })?;
    }

    chan.send(&Message::PushDone { head_b3_hex })?;

    match chan.recv()? {
        Message::PushAccepted { landed_as } => Ok(PushSummary {
            landed_as,
            leaves_sent,
            objects_sent,
        }),
        Message::PushRejected { reason } => Err(P2pError::Protocol(reason)),
        Message::Error { message } => Err(P2pError::Protocol(message)),
        other => Err(P2pError::Protocol(format!(
            "unexpected reply to push: {:?}",
            other
        ))),
    }
}

/// Tests in this module touch the global `IVALDI_KNOWN_PEERS` env var
/// so the TOFU enforcer doesn't write to the developer's real
/// `~/.ivaldi/known_peers`. Cargo runs tests in parallel by default,
/// so guard the env mutation + the TOFU-enforcing call with a
/// process-wide mutex.
#[cfg(test)]
fn tofu_guard() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, OnceLock};
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Run `f` with `IVALDI_KNOWN_PEERS` pointing at a fresh tempfile.
/// `set_var` / `remove_var` are `unsafe` on edition 2024 because env
/// is process-global; we serialize via `tofu_guard` so concurrent
/// tests don't race, which is the documented soundness requirement.
#[cfg(test)]
pub(crate) fn with_isolated_known_peers<R>(f: impl FnOnce() -> R) -> R {
    let _guard = tofu_guard();
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let prev = std::env::var_os("IVALDI_KNOWN_PEERS");
    // SAFETY: serialized by `tofu_guard`; no other thread mutates
    // this env var concurrently for the duration of `f`.
    unsafe {
        std::env::set_var("IVALDI_KNOWN_PEERS", tmp.path());
    }
    let result = f();
    unsafe {
        match prev {
            Some(v) => std::env::set_var("IVALDI_KNOWN_PEERS", v),
            None => std::env::remove_var("IVALDI_KNOWN_PEERS"),
        }
    }
    result
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn transfer_set_includes_hamt_interior_nodes() {
        use crate::cas::Cas;
        use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};
        let cas = crate::cas::MemoryCas::with_hamt_dirs();
        let store = FsStore::new(&cas);
        let entries: Vec<Entry> = (0..crate::fsmerkle::HAMT_DIR_THRESHOLD + 20)
            .map(|i| Entry {
                name: format!("f{:04}", i),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: B3Hash::digest(format!("blob {}", i).as_bytes()),
            })
            .collect();
        let n = entries.len();
        let root = store.put_tree(entries).unwrap();
        assert!(crate::hamt::is_hamt_node(&cas.get(root).unwrap()));

        let mut seen = BTreeSet::new();
        let mut out = BTreeSet::new();
        collect_objects_from_tree(&store, root, &mut seen, &mut out).unwrap();

        // Every collected non-blob hash must be a real CAS object (the blobs
        // were never stored), and there must be strictly more objects than
        // entries: root + interior branches + leaf nodes + blob hashes.
        assert!(out.contains(&root));
        assert!(
            out.len() > n * 2,
            "expected node-per-entry plus interiors, got {} for {} entries",
            out.len(),
            n
        );
        let node_count = out
            .iter()
            .filter(|h| {
                cas.get(**h)
                    .map(|d| crate::hamt::is_hamt_node(&d))
                    .unwrap_or(false)
            })
            .count();
        assert!(node_count > n, "interior nodes missing from transfer set");
    }

    #[test]
    fn parse_url_with_default_port_and_no_timeline() {
        let u = PeerUrl::parse("ivaldi://example.com").unwrap();
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, DEFAULT_PORT);
        assert_eq!(u.timeline, None);
    }

    #[test]
    fn parse_url_with_port() {
        let u = PeerUrl::parse("ivaldi://10.0.0.1:9999").unwrap();
        assert_eq!(u.host, "10.0.0.1");
        assert_eq!(u.port, 9999);
        assert_eq!(u.timeline, None);
    }

    #[test]
    fn parse_url_with_timeline() {
        let u = PeerUrl::parse("ivaldi://example.com:9999/main").unwrap();
        assert_eq!(u.timeline.as_deref(), Some("main"));
    }

    #[test]
    fn parse_url_rejects_non_ivaldi_scheme() {
        assert!(PeerUrl::parse("https://example.com").is_none());
        assert!(PeerUrl::parse("example.com").is_none());
    }

    #[test]
    fn detect_reads_a_hub_address_without_the_scheme() {
        // Two segments or more: whose repository, which one, which timeline.
        for (bare, timeline) in [
            ("www.ivaldihub.com/javanhut/Gladius", None),
            ("www.ivaldihub.com/javanhut/Gladius/", None),
            ("www.ivaldihub.com/javanhut/Gladius/main", Some("main")),
            (
                "localhost:9500/javanhut/Gladius/release/1.0",
                Some("release/1.0"),
            ),
        ] {
            let u = PeerUrl::detect(bare).unwrap();
            assert_eq!(u.owner.as_deref(), Some("javanhut"), "{bare}");
            assert_eq!(u.repo.as_deref(), Some("Gladius"), "{bare}");
            assert_eq!(u.timeline.as_deref(), timeline, "{bare}");
            assert_eq!(u.default_dir(), "Gladius");
            assert_eq!(PeerUrl::parse(&format!("hub://{bare}")), Some(u), "{bare}");
        }
        assert_eq!(PeerUrl::detect("ivaldihub.com//Gladius"), None);
        assert_eq!(PeerUrl::detect("ivaldihub.com/javanhut/Gladius/../x"), None);

        // Fewer: a peer, meaning what it means with the scheme.
        for bare in [
            "ivaldihub.com",
            "ivaldihub.com/main",
            "ivaldihub.com/atmo/",
            "localhost:9418",
            "LOCALHOST/main",
        ] {
            assert!(PeerUrl::detect(bare).is_some(), "{bare} should be detected");
            assert_eq!(
                PeerUrl::detect(bare),
                PeerUrl::parse(&format!("ivaldi://{}", bare)),
                "{bare}"
            );
        }
        // And the scheme still works as it always did.
        assert_eq!(
            PeerUrl::detect("ivaldi://hub/atmo/main"),
            PeerUrl::parse("ivaldi://hub/atmo/main")
        );
    }

    #[test]
    fn hub_addresses_name_an_owner_and_a_repo() {
        let u = PeerUrl::parse("hub://hub.example.com/raven/atmo").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("hub.example.com", DEFAULT_PORT));
        assert_eq!(u.owner.as_deref(), Some("raven"));
        assert_eq!(u.repo.as_deref(), Some("atmo"));
        assert_eq!(u.timeline, None);
        assert_eq!(u.default_dir(), "atmo");

        let u = PeerUrl::detect("hub://10.0.0.5:9500/raven/atmo/release/1.0").unwrap();
        assert_eq!(u.port, 9500);
        assert_eq!(u.timeline.as_deref(), Some("release/1.0"));

        for url in [
            "hub://hub.example.com/raven/atmo",
            "hub://hub.example.com:9500/raven/atmo/feature/x",
        ] {
            assert_eq!(PeerUrl::parse(url).unwrap().to_url(), url);
        }
        for bad in [
            "hub://",
            "hub://host",
            "hub://host/atmo",
            "hub://host//atmo",
            "hub:///raven/atmo",
            "hub://host:port/raven/atmo",
            "hub://host/raven/atmo/../main",
            "hub://host/ra ven/atmo",
        ] {
            assert_eq!(PeerUrl::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn detect_leaves_every_git_form_to_git() {
        for git in [
            "owner/repo", // GitHub shorthand
            "github.com/owner/repo",
            "gitlab.com/group/project",
            "https://git.example.com/owner/repo",
            "http://example.com/owner/repo",
            "git@github.com:owner/repo.git",
            "ssh://git@example.com/owner/repo",
            "example.com:owner/repo", // SCP-style SSH
            "github:owner/repo",
            "",
            ".hidden/repo",
            "with space.com/repo",
        ] {
            assert!(
                PeerUrl::detect(git).is_none(),
                "{git} must not be taken for ivaldi://"
            );
        }
    }

    #[test]
    fn a_clone_is_named_for_the_repo_not_the_timeline_path() {
        let dir = |u: &str| PeerUrl::detect(u).unwrap().default_dir();
        // A hub repo: its name, whatever timeline was asked for.
        assert_eq!(dir("hub.io/me/testRepo/peers/Myself/main"), "testRepo");
        assert_eq!(dir("hub.io/me/ProjectUltron"), "ProjectUltron");
        assert_eq!(dir("hub.io/ProjectUltron/"), "ProjectUltron");
        // A single-repo peer (one path segment): the timeline, as before.
        assert_eq!(dir("ivaldi://peer.lan/main"), "main");
        // Two segments make the first one the repo, by the URL's own rule.
        assert_eq!(dir("ivaldi://peer.lan/release/1.0"), "release");
        // Nothing to go on: the host.
        assert_eq!(dir("peer.lan"), "peer.lan");
    }

    #[test]
    fn a_detected_address_round_trips_through_its_canonical_url() {
        for bare in [
            "ivaldihub.com/javanhut/ProjectUltron",
            "ivaldihub.com/javanhut/ProjectUltron/main",
            "localhost:9500/atmo/",
            "10.0.0.5/main",
            "hub.io",
        ] {
            let u = PeerUrl::detect(bare).unwrap();
            assert_eq!(PeerUrl::parse(&u.to_url()), Some(u.clone()), "{bare}");
        }
    }

    #[test]
    fn parse_url_rejects_empty_host() {
        assert!(PeerUrl::parse("ivaldi://").is_none());
        assert!(PeerUrl::parse("ivaldi:///main").is_none());
    }

    #[test]
    fn parse_url_rejects_bad_port() {
        assert!(PeerUrl::parse("ivaldi://h:notaport").is_none());
        assert!(PeerUrl::parse("ivaldi://h:99999").is_none()); // > u16
    }

    #[test]
    fn blob_assembler_reassembles_contiguous_chunks_and_verifies_hash() {
        let data: Vec<u8> = (0..10_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let hash_hex = hex::encode(B3Hash::digest(&data).as_bytes());
        let mut asm = BlobAssembler::default();
        let total = data.len() as u64;
        let mid = data.len() / 2;

        assert!(
            asm.feed(&hash_hex, total, 0, &data[..mid])
                .unwrap()
                .is_none(),
            "half an object must not surface"
        );
        let wb = asm
            .feed(&hash_hex, total, mid as u64, &data[mid..])
            .unwrap()
            .expect("last chunk completes the object");
        assert_eq!(wb.data, data);
        assert_eq!(wb.hash_hex, hash_hex);
        asm.finish().expect("nothing in flight after completion");
    }

    #[test]
    fn blob_assembler_rejects_hostile_chunk_sequences() {
        let data = vec![7u8; 100];
        let hash_hex = hex::encode(B3Hash::digest(&data).as_bytes());

        // Declared size over the cap: refused before any allocation.
        let err = BlobAssembler::default()
            .feed(&hash_hex, MAX_WIRE_BLOB + 1, 0, &data)
            .unwrap_err();
        assert!(err.to_string().contains("bytes per object"), "{err}");

        // First chunk not at offset 0.
        assert!(
            BlobAssembler::default()
                .feed(&hash_hex, 100, 10, &data[10..])
                .is_err()
        );

        // Gap between chunks.
        let mut asm = BlobAssembler::default();
        asm.feed(&hash_hex, 100, 0, &data[..40]).unwrap();
        assert!(asm.feed(&hash_hex, 100, 60, &data[60..]).is_err());

        // Interleaved second object while the first is unfinished.
        let mut asm = BlobAssembler::default();
        asm.feed(&hash_hex, 100, 0, &data[..40]).unwrap();
        let other = hex::encode(B3Hash::digest(b"other").as_bytes());
        assert!(asm.feed(&other, 5, 0, b"aaaaa").is_err());

        // More bytes than declared.
        let mut asm = BlobAssembler::default();
        asm.feed(&hash_hex, 50, 0, &data[..40]).unwrap();
        assert!(asm.feed(&hash_hex, 50, 40, &data[40..]).is_err());

        // Completed object whose bytes don't match the declared hash.
        let lying_hash = hex::encode(B3Hash::digest(b"something else").as_bytes());
        let err = BlobAssembler::default()
            .feed(&lying_hash, 100, 0, &data)
            .unwrap_err();
        assert!(err.to_string().contains("hash mismatch"), "{err}");

        // Stream ending mid-object is a loud error.
        let mut asm = BlobAssembler::default();
        asm.feed(&hash_hex, 100, 0, &data[..40]).unwrap();
        assert!(asm.finish().is_err());
    }

    #[test]
    fn end_to_end_fetch_over_localhost() {
        // Set up a serving repo with one commit + one blob, then drop the
        // handle so the spawned server thread can open redb fresh.
        let server_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(server_dir.path()).unwrap();
        {
            let mut server_repo = crate::repo::Repo::open(server_dir.path()).unwrap();
            let cas = crate::cas::FileCas::new(server_dir.path().join(".ivaldi/objects")).unwrap();
            let store = crate::fsmerkle::FsStore::new(&cas);
            let (blob_hash, _) = store.put_blob(b"hello p2p").unwrap();
            use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
            let tree_hash = store
                .put_tree(vec![Entry {
                    name: "greet.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob_hash,
                }])
                .unwrap();
            server_repo
                .commit(tree_hash, "tester <t@x>", "first p2p commit")
                .unwrap();
        }

        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();

        let peers_path = server_dir.path().join(".ivaldi/authorized_peers");
        let peer_store = PeerStore::new(peers_path);
        peer_store.trust(client_id.public, Some("client")).unwrap();

        // Bind to an ephemeral port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // Server thread: accept exactly one connection.
        let server_id_clone = server_id.clone();
        let server_root = server_dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let repo = std::sync::Mutex::new(crate::repo::Repo::open(&server_root).unwrap());
            let store = PeerStore::new(server_root.join(".ivaldi/authorized_peers"));
            accept_one(&repo, stream, &server_id_clone, &store).unwrap();
        });

        // Client.
        let client_dir = tempfile::tempdir().unwrap();
        let target = client_dir.path().join("clone");
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}/main", port)).unwrap();
        let summary = with_isolated_known_peers(|| {
            fetch_into_with_policy(
                &url,
                &target,
                &client_id,
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        })
        .expect("fetch should succeed");
        assert_eq!(summary.timeline, "main");
        assert_eq!(summary.leaves_imported, 1);
        // Two objects ship: the file blob + the tree-node containing it.
        assert_eq!(summary.blobs_imported, 2);

        // Working tree contains the file with the right content.
        let materialized = std::fs::read_to_string(target.join("greet.txt")).unwrap();
        assert_eq!(materialized, "hello p2p");

        handle.join().unwrap();
    }

    #[test]
    fn untrusted_peer_is_rejected() {
        let server_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(server_dir.path()).unwrap();
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        // Note: we deliberately do NOT trust the client.
        let peer_store = PeerStore::new(server_dir.path().join(".ivaldi/authorized_peers"));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_id_clone = server_id.clone();
        let server_root = server_dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let repo = std::sync::Mutex::new(crate::repo::Repo::open(&server_root).unwrap());
            let store = PeerStore::new(server_root.join(".ivaldi/authorized_peers"));
            // Expect this to err with PeerNotAuthorized.
            let _ = accept_one(&repo, stream, &server_id_clone, &store);
        });

        let _ = peer_store; // keep alive to prove we never trusted

        let client_dir = tempfile::tempdir().unwrap();
        let target = client_dir.path().join("clone");
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}/main", port)).unwrap();
        let res = with_isolated_known_peers(|| {
            fetch_into_with_policy(
                &url,
                &target,
                &client_id,
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        });
        assert!(res.is_err(), "fetch should fail for untrusted peer");

        handle.join().unwrap();
    }

    /// Bob pushes his timeline to Alice; Alice's repo gains a
    /// `peers/bob/main` timeline whose tree matches Bob's tip.
    #[test]
    fn end_to_end_push_lands_under_peers_namespace() {
        // Alice's serve repo (empty).
        let alice_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(alice_dir.path()).unwrap();

        let alice_id = Identity::generate().unwrap();
        let bob_id = Identity::generate().unwrap();

        let peer_store = PeerStore::new(alice_dir.path().join(".ivaldi/authorized_peers"));
        peer_store.trust(bob_id.public, Some("bob")).unwrap();

        // Bob's source repo with a real commit.
        let bob_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(bob_dir.path()).unwrap();
        let bob_head_blake3;
        {
            let mut bob_repo = crate::repo::Repo::open(bob_dir.path()).unwrap();
            let cas = crate::cas::FileCas::new(bob_dir.path().join(".ivaldi/objects")).unwrap();
            let store = crate::fsmerkle::FsStore::new(&cas);
            let (blob_hash, _) = store.put_blob(b"bob's contribution").unwrap();
            use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
            let tree_hash = store
                .put_tree(vec![Entry {
                    name: "bob.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob_hash,
                }])
                .unwrap();
            let r = bob_repo
                .commit(tree_hash, "bob <bob@x>", "from bob")
                .unwrap();
            bob_head_blake3 = r.hash;
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        // Share Alice's repo between the server thread and this test
        // thread (redb is single-handle per file).
        let alice_repo_arc = std::sync::Arc::new(std::sync::Mutex::new(
            crate::repo::Repo::open(alice_dir.path()).unwrap(),
        ));
        let alice_id_clone = alice_id.clone();
        let alice_root = alice_dir.path().to_path_buf();
        let alice_peer_path = alice_root.join(".ivaldi/authorized_peers");
        let alice_repo_for_server = alice_repo_arc.clone();
        let server_handle = std::thread::spawn(move || {
            let _ = serve_with_repo(
                &format!("127.0.0.1:{}", port),
                alice_repo_for_server,
                &alice_id_clone,
                alice_peer_path,
            );
        });
        // Wait for the listener to bind.
        for _ in 0..50 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // Bob pushes.
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}", port)).unwrap();
        let summary = with_isolated_known_peers(|| {
            let mut bob_repo = crate::repo::Repo::open(bob_dir.path()).unwrap();
            push_to(
                &url,
                &mut bob_repo,
                &bob_id,
                "main",
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        })
        .expect("push should succeed");
        assert_eq!(summary.landed_as, "peers/bob/main");
        assert!(summary.leaves_sent >= 1);

        // Inspect Alice's shared repo handle. Wait briefly for the
        // server worker to release the mutex after replying PushAccepted.
        for _ in 0..50 {
            if let Ok(g) = alice_repo_arc.try_lock()
                && let Ok(Some(idx)) = g.get_timeline_head("peers/bob/main")
            {
                let leaf = g.get_leaf(idx).unwrap().unwrap();
                assert_eq!(leaf.hash(), bob_head_blake3);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        drop(server_handle);
        panic!("alice never observed peers/bob/main");
    }

    /// Helper: forge a repo and seal one commit containing `name` → `body`.
    /// Returns the commit's tree hash.
    fn seal_file(dir: &Path, name: &str, body: &[u8]) -> crate::hash::B3Hash {
        let mut repo = crate::repo::Repo::open(dir).unwrap();
        let cas = crate::cas::FileCas::new(dir.join(".ivaldi/objects")).unwrap();
        let store = crate::fsmerkle::FsStore::new(&cas);
        let (blob_hash, _) = store.put_blob(body).unwrap();
        use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
        let tree_hash = store
            .put_tree(vec![Entry {
                name: name.into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: blob_hash,
            }])
            .unwrap();
        repo.commit(tree_hash, "tester <t@x>", &format!("seal {}", name))
            .unwrap();
        tree_hash
    }

    /// The core remap case: the served timeline does NOT start at MMR index
    /// 0 on the server (other timelines occupy the low indices). The client
    /// must land the chain with parents rewritten into its own index space.
    #[test]
    fn fetch_remaps_parent_indices_when_server_indices_are_shifted() {
        let server_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(server_dir.path()).unwrap();
        {
            let mut repo = crate::repo::Repo::open(server_dir.path()).unwrap();
            let cas = crate::cas::FileCas::new(server_dir.path().join(".ivaldi/objects")).unwrap();
            let store = crate::fsmerkle::FsStore::new(&cas);
            let (blob, _) = store.put_blob(b"scratch").unwrap();
            use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
            let scratch_tree = store
                .put_tree(vec![Entry {
                    name: "s.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob,
                }])
                .unwrap();
            // Two throwaway leaves on an unrelated timeline occupy indices 0-1.
            let mut l0 = crate::leaf::Leaf::new(scratch_tree, "scratch", "t <t@x>", 1, "s0");
            l0.prev_idx = crate::leaf::NO_PARENT;
            let r0 = repo.commit_raw(l0, "scratch").unwrap();
            assert_eq!(r0.index, 0);
            let mut l1 = crate::leaf::Leaf::new(scratch_tree, "scratch", "t <t@x>", 2, "s1");
            l1.prev_idx = 0;
            repo.commit_raw(l1, "scratch").unwrap();
        }
        // "main" now starts at server index 2.
        seal_file(server_dir.path(), "one.txt", b"first");
        seal_file(server_dir.path(), "two.txt", b"second");
        {
            let repo = crate::repo::Repo::open(server_dir.path()).unwrap();
            assert_eq!(repo.get_timeline_head("main").unwrap(), Some(3));
        }

        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let peer_store = PeerStore::new(server_dir.path().join(".ivaldi/authorized_peers"));
        peer_store.trust(client_id.public, Some("client")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_id_clone = server_id.clone();
        let server_root = server_dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let repo = std::sync::Mutex::new(crate::repo::Repo::open(&server_root).unwrap());
            let store = PeerStore::new(server_root.join(".ivaldi/authorized_peers"));
            accept_one(&repo, stream, &server_id_clone, &store).unwrap();
        });

        let client_dir = tempfile::tempdir().unwrap();
        let target = client_dir.path().join("clone");
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}/main", port)).unwrap();
        let summary = with_isolated_known_peers(|| {
            fetch_into_with_policy(
                &url,
                &target,
                &client_id,
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        })
        .expect("fetch should succeed");
        assert_eq!(summary.leaves_imported, 2);

        // Client chain must be self-consistent: head at local index 1 with
        // prev pointing at local index 0, which is a root.
        let client_repo = crate::repo::Repo::open(&target).unwrap();
        let head = client_repo.get_timeline_head("main").unwrap().unwrap();
        assert_eq!(
            head, 1,
            "client indices must start at 0, not mirror the server's"
        );
        let head_leaf = client_repo.get_leaf(head).unwrap().unwrap();
        assert_eq!(head_leaf.prev_idx, 0);
        let root_leaf = client_repo.get_leaf(0).unwrap().unwrap();
        assert_eq!(root_leaf.prev_idx, crate::leaf::NO_PARENT);
        assert_eq!(head_leaf.message, "seal two.txt");

        // Workspace materialized from the true head.
        assert_eq!(
            std::fs::read_to_string(target.join("two.txt")).unwrap(),
            "second"
        );

        // Full integrity check on the clone (drop the handle first — redb is
        // single-open per file).
        drop(client_repo);
        let report = crate::verify::verify(&target, true);
        assert!(
            report.ok,
            "verify --full failed on clone: {:?}",
            report.checks
        );

        handle.join().unwrap();
    }

    /// Pushing into a recipient that already has history must remap the
    /// pushed chain's parents, never graft it onto the recipient's leaves.
    /// A second identical push must be an idempotent no-op.
    #[test]
    fn push_into_repo_with_existing_history_remaps_and_is_idempotent() {
        // Alice already has two seals on main (indices 0-1).
        let alice_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(alice_dir.path()).unwrap();
        seal_file(alice_dir.path(), "alice1.txt", b"a1");
        seal_file(alice_dir.path(), "alice2.txt", b"a2");

        let alice_id = Identity::generate().unwrap();
        let bob_id = Identity::generate().unwrap();
        let peer_store = PeerStore::new(alice_dir.path().join(".ivaldi/authorized_peers"));
        peer_store.trust(bob_id.public, Some("bob")).unwrap();

        // Bob has a two-seal chain at indices 0-1 in HIS repo.
        let bob_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(bob_dir.path()).unwrap();
        seal_file(bob_dir.path(), "bob1.txt", b"b1");
        let bob_tip_tree = seal_file(bob_dir.path(), "bob2.txt", b"b2");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let alice_repo_arc = std::sync::Arc::new(std::sync::Mutex::new(
            crate::repo::Repo::open(alice_dir.path()).unwrap(),
        ));
        let alice_id_clone = alice_id.clone();
        let alice_peer_path = alice_dir.path().join(".ivaldi/authorized_peers");
        let alice_repo_for_server = alice_repo_arc.clone();
        let _server = std::thread::spawn(move || {
            let _ = serve_with_repo(
                &format!("127.0.0.1:{}", port),
                alice_repo_for_server,
                &alice_id_clone,
                alice_peer_path,
            );
        });
        for _ in 0..50 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}", port)).unwrap();
        let push_once = |ids: &Identity| {
            let mut bob_repo = crate::repo::Repo::open(bob_dir.path()).unwrap();
            push_to(
                &url,
                &mut bob_repo,
                ids,
                "main",
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        };
        let summary =
            with_isolated_known_peers(|| push_once(&bob_id)).expect("first push should succeed");
        assert_eq!(summary.landed_as, "peers/bob/main");

        // Wait for the worker to land it, then check the remapped chain.
        let check = |expected_total: u64| {
            for _ in 0..100 {
                if let Ok(g) = alice_repo_arc.try_lock()
                    && let Ok(Some(head)) = g.get_timeline_head("peers/bob/main")
                {
                    // Bob's leaves must land at indices 2-3 (after
                    // Alice's), with parents remapped accordingly.
                    assert_eq!(head, 3);
                    let head_leaf = g.get_leaf(head).unwrap().unwrap();
                    assert_eq!(head_leaf.prev_idx, 2);
                    assert_eq!(head_leaf.tree_root, bob_tip_tree);
                    let first = g.get_leaf(2).unwrap().unwrap();
                    assert_eq!(first.prev_idx, crate::leaf::NO_PARENT);
                    assert_eq!(g.commit_count(), expected_total);
                    // Alice's own history is untouched.
                    assert_eq!(g.get_timeline_head("main").unwrap(), Some(1));
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            panic!("alice never observed peers/bob/main");
        };
        check(4);

        // Idempotent re-push: no new leaves, still accepted.
        let summary2 =
            with_isolated_known_peers(|| push_once(&bob_id)).expect("re-push should succeed");
        assert_eq!(summary2.landed_as, "peers/bob/main");
        assert_eq!(summary2.leaves_sent, 0);
        assert_eq!(summary2.objects_sent, 0);
        check(4);
        // New work above the negotiated boundary keeps remapped parents and
        // sends only the new blob and tree, not either historical snapshot.
        let next_tree = seal_file(bob_dir.path(), "bob3.txt", b"b3");
        let delta = with_isolated_known_peers(|| push_once(&bob_id)).unwrap();
        assert_eq!(delta.leaves_sent, 1);
        assert_eq!(delta.objects_sent, 2);
        let receiver = alice_repo_arc.lock().unwrap();
        let head = receiver
            .get_timeline_head("peers/bob/main")
            .unwrap()
            .unwrap();
        let leaf = receiver.get_leaf(head).unwrap().unwrap();
        assert_eq!(receiver.commit_count(), 5);
        assert_eq!(leaf.prev_idx, 3);
        assert_eq!(leaf.tree_root, next_tree);
        // (No verify --full here: the serve thread keeps Alice's redb handle
        // open for the process lifetime, and redb is single-open per file.)
    }

    /// A wire leaf whose parent index was never transferred must be rejected
    /// outright — landing it would graft onto unrelated local history.
    #[test]
    fn lander_rejects_parent_index_that_was_never_transferred() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        // Recipient has one unrelated seal at index 0 — the graft target.
        seal_file(dir.path(), "local.txt", b"local");
        let mut repo = crate::repo::Repo::open(dir.path()).unwrap();
        let before = repo.commit_count();

        // Attacker/sender leaf claiming parent at sender index 0, but leaf 0
        // was never part of the transfer.
        let mut evil = crate::leaf::Leaf::new(
            crate::hash::B3Hash::digest(b"tree"),
            "main",
            "evil <e@x>",
            0,
            "graft me",
        );
        evil.prev_idx = 0;
        let wl = WireLeaf {
            canonical: evil.canonical_bytes(),
            sender_idx: 5,
        };

        let mut lander = LeafLander::default();
        let err = lander
            .land(&mut repo, "peers/evil/main", &wl)
            .expect_err("unmapped parent must be rejected");
        assert!(err.to_string().contains("never transferred"), "{}", err);
        // Old state intact: nothing landed.
        assert_eq!(repo.commit_count(), before);
        assert!(repo.get_timeline_head("peers/evil/main").unwrap().is_none());
    }

    /// A leaf sent without a sender index (old peer) is refused, not guessed.
    #[test]
    fn lander_rejects_leaf_without_sender_idx() {
        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        let mut repo = crate::repo::Repo::open(dir.path()).unwrap();
        let leaf =
            crate::leaf::Leaf::new(crate::hash::B3Hash::digest(b"t"), "main", "a <a@x>", 0, "m");
        let wl = WireLeaf {
            canonical: leaf.canonical_bytes(),
            sender_idx: u64::MAX,
        };
        let mut lander = LeafLander::default();
        assert!(lander.land(&mut repo, "main", &wl).is_err());
        assert_eq!(repo.commit_count(), 0);
    }

    /// A scripted "server" that reports a tip which never arrived: the fetch
    /// must fail and the half-forged target directory must be removed so an
    /// immediate retry is possible.
    #[test]
    fn fetch_rejects_wrong_done_head_and_cleans_up_target() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_id_clone = server_id.clone();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut chan = Channel::accept(stream, &server_id_clone).unwrap();
            // Expect WantTimeline (the URL pins /main).
            match chan.recv().unwrap() {
                Message::WantTimeline { .. } => {}
                other => panic!("unexpected: {:?}", other),
            }
            let leaf = crate::leaf::Leaf::new(
                crate::hash::B3Hash::digest(b"tree"),
                "main",
                "srv <s@x>",
                0,
                "only leaf",
            );
            chan.send(&Message::Bundle {
                leaves: vec![WireLeaf {
                    canonical: leaf.canonical_bytes(),
                    sender_idx: 0,
                }],
                blobs: Vec::new(),
            })
            .unwrap();
            // Claim a tip that was never sent.
            chan.send(&Message::Done {
                head_b3_hex: "00".repeat(32),
            })
            .unwrap();
            // Keep the connection open until the client is done.
            let _ = chan.recv();
        });

        let client_dir = tempfile::tempdir().unwrap();
        let target = client_dir.path().join("clone");
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}/main", port)).unwrap();
        let res = with_isolated_known_peers(|| {
            fetch_into_with_policy(
                &url,
                &target,
                &client_id,
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        });
        let err = res.expect_err("fetch must fail on tip mismatch");
        assert!(err.to_string().contains("never arrived"), "{}", err);
        assert!(
            !target.exists(),
            "half-forged target must be removed on failure"
        );
        handle.join().unwrap();
    }

    /// A stream that dies before `Done` must fail the fetch and remove the
    /// target directory (no debris tripping the retry guard).
    #[test]
    fn fetch_cleans_up_target_on_truncated_stream() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_id_clone = server_id.clone();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut chan = Channel::accept(stream, &server_id_clone).unwrap();
            match chan.recv().unwrap() {
                Message::WantTimeline { .. } => {}
                other => panic!("unexpected: {:?}", other),
            }
            let leaf = crate::leaf::Leaf::new(
                crate::hash::B3Hash::digest(b"tree"),
                "main",
                "srv <s@x>",
                0,
                "only leaf",
            );
            chan.send(&Message::Bundle {
                leaves: vec![WireLeaf {
                    canonical: leaf.canonical_bytes(),
                    sender_idx: 0,
                }],
                blobs: Vec::new(),
            })
            .unwrap();
            // Drop the connection before Done.
            chan.shutdown();
        });

        let client_dir = tempfile::tempdir().unwrap();
        let target = client_dir.path().join("clone");
        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}/main", port)).unwrap();
        let res = with_isolated_known_peers(|| {
            fetch_into_with_policy(
                &url,
                &target,
                &client_id,
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        });
        assert!(res.is_err(), "fetch must fail on truncated stream");
        assert!(
            !target.exists(),
            "half-forged target must be removed on failure"
        );
        handle.join().unwrap();
    }

    /// Two clients hit the threaded `serve` simultaneously and both must
    /// receive correct data. Validates Slice B's thread-per-connection
    /// model (fresh `Repo` per worker, no cross-thread state sharing).
    #[test]
    fn serve_handles_concurrent_clients() {
        let server_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(server_dir.path()).unwrap();
        {
            let mut server_repo = crate::repo::Repo::open(server_dir.path()).unwrap();
            let cas = crate::cas::FileCas::new(server_dir.path().join(".ivaldi/objects")).unwrap();
            let store = crate::fsmerkle::FsStore::new(&cas);
            let (blob_hash, _) = store.put_blob(b"concurrent body").unwrap();
            use crate::fsmerkle::{Entry, MODE_FILE, NodeKind};
            let tree_hash = store
                .put_tree(vec![Entry {
                    name: "shared.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob_hash,
                }])
                .unwrap();
            server_repo
                .commit(tree_hash, "tester <t@x>", "shared commit")
                .unwrap();
        }

        let server_id = Identity::generate().unwrap();
        let alice_id = Identity::generate().unwrap();
        let bob_id = Identity::generate().unwrap();

        let peer_store = PeerStore::new(server_dir.path().join(".ivaldi/authorized_peers"));
        peer_store.trust(alice_id.public, Some("alice")).unwrap();
        peer_store.trust(bob_id.public, Some("bob")).unwrap();

        // Spin up the real threaded serve loop on an ephemeral port.
        // We fire it on a background thread and tear it down by killing
        // the process when the test exits — `serve` blocks forever, so
        // we can't join it cleanly. The test passes as soon as both
        // client fetches complete.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // release port; serve() rebinds it

        let server_root = server_dir.path().to_path_buf();
        let peer_path = server_root.join(".ivaldi/authorized_peers");
        let shared_repo = std::sync::Arc::new(std::sync::Mutex::new(
            crate::repo::Repo::open(&server_root).unwrap(),
        ));
        let server_id_clone = server_id.clone();
        let shared_repo_for_server = shared_repo.clone();
        let server_handle = std::thread::spawn(move || {
            let _ = serve_with_repo(
                &format!("127.0.0.1:{}", port),
                shared_repo_for_server,
                &server_id_clone,
                peer_path,
            );
        });

        // Give the listener a beat to bind. (Race-free alternative would
        // be to wire a "ready" channel in serve, but that's bigger churn
        // than this test warrants.)
        for _ in 0..50 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let url_str = format!("ivaldi://127.0.0.1:{}/main", port);
        let alice_dir = tempfile::tempdir().unwrap();
        let bob_dir = tempfile::tempdir().unwrap();
        let alice_target = alice_dir.path().join("clone-a");
        let bob_target = bob_dir.path().join("clone-b");

        let alice_url = url_str.clone();
        let bob_url = url_str.clone();
        let (alice_res, bob_res) = with_isolated_known_peers(|| {
            let policy = crate::known_peers::TofuPolicy::AcceptAll;
            let alice_t = std::thread::spawn(move || {
                let url = PeerUrl::parse(&alice_url).unwrap();
                fetch_into_with_policy(&url, &alice_target, &alice_id, policy)
            });
            let bob_t = std::thread::spawn(move || {
                let url = PeerUrl::parse(&bob_url).unwrap();
                fetch_into_with_policy(&url, &bob_target, &bob_id, policy)
            });
            (alice_t.join().unwrap(), bob_t.join().unwrap())
        });
        assert!(alice_res.is_ok(), "alice fetch failed: {:?}", alice_res);
        assert!(bob_res.is_ok(), "bob fetch failed: {:?}", bob_res);

        let alice_content =
            std::fs::read_to_string(alice_dir.path().join("clone-a/shared.txt")).unwrap();
        let bob_content =
            std::fs::read_to_string(bob_dir.path().join("clone-b/shared.txt")).unwrap();
        assert_eq!(alice_content, "concurrent body");
        assert_eq!(bob_content, "concurrent body");

        // Leave the serve thread running — it will be torn down when the
        // test process exits. Cleaner shutdown is a follow-up.
        drop(server_handle);
    }

    #[test]
    fn large_blob_streams_in_chunks_over_localhost_push() {
        // 6 MiB: over INLINE_BLOB_MAX (1 MiB) so it must stream as BlobChunk
        // slices, and over the ~4 MiB single-object ceiling the v1 JSON
        // framing had — the case this protocol rev exists to fix.
        let payload: Vec<u8> = (0..6 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();

        let alice_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(alice_dir.path()).unwrap();
        seal_file(alice_dir.path(), "existing.txt", b"already here");

        let alice_id = Identity::generate().unwrap();
        let bob_id = Identity::generate().unwrap();
        let peer_store = PeerStore::new(alice_dir.path().join(".ivaldi/authorized_peers"));
        peer_store.trust(bob_id.public, Some("bob")).unwrap();

        let bob_dir = tempfile::tempdir().unwrap();
        crate::forge::forge(bob_dir.path()).unwrap();
        let bob_tree = seal_file(bob_dir.path(), "big.bin", &payload);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let alice_repo_arc = std::sync::Arc::new(std::sync::Mutex::new(
            crate::repo::Repo::open(alice_dir.path()).unwrap(),
        ));
        let alice_id_clone = alice_id.clone();
        let alice_peer_path = alice_dir.path().join(".ivaldi/authorized_peers");
        let alice_repo_for_server = alice_repo_arc.clone();
        let _server = std::thread::spawn(move || {
            let _ = serve_with_repo(
                &format!("127.0.0.1:{}", port),
                alice_repo_for_server,
                &alice_id_clone,
                alice_peer_path,
            );
        });
        for _ in 0..50 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let url = PeerUrl::parse(&format!("ivaldi://127.0.0.1:{}", port)).unwrap();
        let summary = with_isolated_known_peers(|| {
            let mut bob_repo = crate::repo::Repo::open(bob_dir.path()).unwrap();
            push_to(
                &url,
                &mut bob_repo,
                &bob_id,
                "main",
                crate::known_peers::TofuPolicy::AcceptAll,
            )
        })
        .expect("push with a 6 MiB blob should succeed");
        assert_eq!(summary.landed_as, "peers/bob/main");

        // Wait for the landing worker, then read the blob back through the
        // landed tree — proving the chunked bytes reassembled intact.
        let alice_cas = crate::cas::FileCas::new(alice_dir.path().join(".ivaldi/objects")).unwrap();
        let store = crate::fsmerkle::FsStore::new(&alice_cas);
        for attempt in 0..100 {
            if let Ok(tree) = store.load_tree(bob_tree) {
                let entry = tree.find_entry("big.bin").expect("big.bin in landed tree");
                let (_, content) = store.load_blob(entry.hash).expect("blob readable");
                assert_eq!(content, payload, "blob bytes must survive chunking");
                if let Ok(g) = alice_repo_arc.try_lock() {
                    assert!(g.get_timeline_head("peers/bob/main").unwrap().is_some());
                }
                return;
            }
            if attempt == 99 {
                panic!("6 MiB blob never landed in the server CAS");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    fn peer_url_carries_repo_when_two_segments_given() {
        // One segment is still the timeline — every pre-hub URL is untouched.
        let u = PeerUrl::parse("ivaldi://h:9500/main").unwrap();
        assert_eq!(u.repo, None);
        assert_eq!(u.timeline.as_deref(), Some("main"));

        // Two segments: repo, then timeline.
        let u = PeerUrl::parse("ivaldi://hub:9418/atmosphere/main").unwrap();
        assert_eq!(u.repo.as_deref(), Some("atmosphere"));
        assert_eq!(u.timeline.as_deref(), Some("main"));

        // Trailing slash: name the repo, let the server pick the timeline.
        let u = PeerUrl::parse("ivaldi://hub/atmosphere/").unwrap();
        assert_eq!(u.repo.as_deref(), Some("atmosphere"));
        assert_eq!(u.timeline, None);

        // Bare host is unchanged.
        let u = PeerUrl::parse("ivaldi://hub").unwrap();
        assert_eq!((u.repo, u.timeline), (None, None));
    }

    /// A leaf may name any `tree_root` it likes; the push must not be
    /// accepted unless the objects behind it actually arrived.
    #[test]
    fn push_verification_rejects_references_to_absent_objects() {
        use crate::cas::FileCas;
        use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};

        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        // A complete tree passes.
        let (blob, _) = store.put_blob(b"present").unwrap();
        let good = store
            .put_tree(vec![Entry {
                name: "there.txt".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: blob,
            }])
            .unwrap();
        cas.flush().unwrap();
        verify_trees_present(&cas, &[good]).expect("a fully-shipped tree is accepted");

        // A tree whose blob was never stored is refused. The tree node itself
        // exists, so only the blob check can catch this one.
        let phantom = B3Hash::digest(b"an object nobody sent");
        let dangling = store
            .put_tree(vec![Entry {
                name: "missing.txt".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: phantom,
            }])
            .unwrap();
        cas.flush().unwrap();
        let err = verify_trees_present(&cas, &[dangling])
            .expect_err("a tree naming an absent blob must be refused");
        assert!(err.to_string().contains(&phantom.to_string()), "{err}");

        // A tree_root that was never sent at all is refused too.
        assert!(
            verify_trees_present(&cas, &[B3Hash::digest(b"no such tree")]).is_err(),
            "an absent tree root must be refused"
        );
    }

    /// Cleanup after a refused push must remove only what that push brought
    /// in and nothing else can reach.
    #[test]
    fn refused_push_discards_only_its_own_unreferenced_objects() {
        use crate::cas::{Cas, FileCas};
        use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};

        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        let entry = |name: &str, hash| Entry {
            name: name.into(),
            mode: MODE_FILE,
            kind: NodeKind::Blob,
            hash,
        };

        // Content the store already held before the push.
        let (preexisting, _) = store.put_blob(b"already here").unwrap();
        // Content the push brought in, referenced by a leaf that did land.
        let (landed_blob, _) = store.put_blob(b"landed by this push").unwrap();
        let landed_root = store
            .put_tree(vec![
                entry("old.txt", preexisting),
                entry("new.txt", landed_blob),
            ])
            .unwrap();
        // Content the push brought in that nothing references.
        let (orphan, _) = store.put_blob(b"orphan from a refused push").unwrap();
        cas.flush().unwrap();

        // The tree node itself also arrived over the wire.
        let introduced: BTreeSet<B3Hash> = [landed_blob, orphan, landed_root].into_iter().collect();

        discard_unreachable(&cas, &introduced, &[landed_root]);

        assert!(
            cas.has(preexisting).unwrap(),
            "content that predates the push is never a candidate"
        );
        assert!(
            cas.has(landed_blob).unwrap(),
            "content reachable from a landed leaf must survive"
        );
        assert!(
            cas.has(landed_root).unwrap(),
            "the landed tree node itself must survive"
        );
        assert!(
            !cas.has(orphan).unwrap(),
            "unreferenced arrival is discarded"
        );
    }

    /// A push that landed nothing leaves nothing behind — but still must not
    /// touch what was already there.
    #[test]
    fn push_that_landed_nothing_discards_all_it_introduced() {
        use crate::cas::{Cas, FileCas};
        use crate::fsmerkle::FsStore;

        let dir = tempfile::tempdir().unwrap();
        let cas = FileCas::new(dir.path().join("objects")).unwrap();
        let store = FsStore::new(&cas);

        let (preexisting, _) = store.put_blob(b"already here").unwrap();
        let (a, _) = store.put_blob(b"truncated push part a").unwrap();
        let (b, _) = store.put_blob(b"truncated push part b").unwrap();
        cas.flush().unwrap();

        let introduced: BTreeSet<B3Hash> = [a, b].into_iter().collect();
        discard_unreachable(&cas, &introduced, &[]);

        assert!(
            cas.has(preexisting).unwrap(),
            "pre-existing content survives"
        );
        assert!(!cas.has(a).unwrap());
        assert!(!cas.has(b).unwrap());
    }

    /// Messages in a queue. No socket, no handshake, no encryption — used to
    /// drive the protocol without standing up a transport.
    struct MemChannel {
        inbox: std::collections::VecDeque<Message>,
        outbox: Vec<Message>,
    }
    impl MessageChannel for MemChannel {
        fn send(&mut self, msg: &Message) -> Result<(), P2pError> {
            self.outbox.push(msg.clone());
            Ok(())
        }
        fn recv(&mut self) -> Result<Message, P2pError> {
            // An empty inbox is the peer hanging up, which is how
            // `serve_connection` learns a conversation is over.
            self.inbox
                .pop_front()
                .ok_or_else(|| P2pError::Io("peer hung up".into()))
        }
    }

    /// Seed a repository with one commit, or none at all.
    fn seeded_repo(dir: &std::path::Path, with_commit: bool) -> crate::repo::Repo {
        crate::forge::forge(dir).unwrap();
        if with_commit {
            use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};
            let cas = crate::cas::FileCas::new(dir.join(".ivaldi/objects")).unwrap();
            let store = FsStore::new(&cas);
            let (blob, _) = store.put_blob(b"seed").unwrap();
            let tree = store
                .put_tree(vec![Entry {
                    name: "f.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob,
                }])
                .unwrap();
            let mut repo = crate::repo::Repo::open(dir).unwrap();
            repo.commit(tree, "tester <t@x>", "seed").unwrap();
        }
        crate::repo::Repo::open(dir).unwrap()
    }

    /// Wanting a timeline that isn't there must come back as a message the
    /// client can print, not a closed socket.
    #[test]
    fn a_missing_timeline_is_answered_not_hung_up_on() {
        let empty_dir = tempfile::tempdir().unwrap();
        let empty = Mutex::new(seeded_repo(empty_dir.path(), false));
        let mut chan = MemChannel {
            inbox: std::collections::VecDeque::from([Message::WantTimeline {
                timeline: "main".into(),
                have: vec![],
            }]),
            outbox: Vec::new(),
        };
        serve_connection(&empty, &mut chan, "tester", &mut |_, _| {}).unwrap();
        match chan.outbox.as_slice() {
            [Message::Error { message }] => assert!(
                message.contains("empty"),
                "a freshly forged repo should say so, got {message:?}"
            ),
            other => panic!("expected one Error, got {other:?}"),
        }

        // With timelines present, the error names what is actually there.
        let seeded_dir = tempfile::tempdir().unwrap();
        let seeded = Mutex::new(seeded_repo(seeded_dir.path(), true));
        let mut chan = MemChannel {
            inbox: std::collections::VecDeque::from([Message::WantTimeline {
                timeline: "nosuch".into(),
                have: vec![],
            }]),
            outbox: Vec::new(),
        };
        serve_connection(&seeded, &mut chan, "tester", &mut |_, _| {}).unwrap();
        match chan.outbox.as_slice() {
            [Message::Error { message }] => {
                assert!(message.contains("nosuch"), "{message}");
                assert!(
                    message.contains("main"),
                    "should list what exists: {message}"
                );
            }
            other => panic!("expected one Error, got {other:?}"),
        }
    }

    /// Runs `step` with the number of messages left each time the server
    /// touches the network, sending or receiving.
    struct WatchedChannel<F: FnMut(usize)> {
        inner: MemChannel,
        step: F,
    }
    impl<F: FnMut(usize)> MessageChannel for WatchedChannel<F> {
        fn send(&mut self, msg: &Message) -> Result<(), P2pError> {
            (self.step)(self.inner.inbox.len());
            self.inner.send(msg)
        }
        fn recv(&mut self) -> Result<Message, P2pError> {
            (self.step)(self.inner.inbox.len());
            self.inner.recv()
        }
    }
    fn watched<F: FnMut(usize)>(inbox: Vec<Message>, step: F) -> WatchedChannel<F> {
        WatchedChannel {
            inner: MemChannel {
                inbox: inbox.into(),
                outbox: Vec::new(),
            },
            step,
        }
    }

    /// Every message a client sends to push `repo`'s `main` in full.
    fn push_messages(repo: &crate::repo::Repo) -> Vec<Message> {
        use crate::cas::Cas;
        let head = repo.get_timeline_head("main").unwrap().unwrap();
        let (leaves, _) = reachable_leaves(repo, head, &BTreeSet::new()).unwrap();
        let cas = open_cas(repo).unwrap();
        let roots: Vec<B3Hash> = leaves.values().map(|l| l.tree_root).collect();
        let blobs = tree_objects(&cas, &roots)
            .unwrap()
            .into_iter()
            .map(|h| WireBlob {
                hash_hex: h.to_hex(),
                data: cas.get(h).unwrap(),
            })
            .collect();
        vec![
            Message::PushStart {
                timeline: "main".into(),
            },
            Message::PushBundle {
                leaves: Vec::new(),
                blobs,
            },
            Message::PushBundle {
                leaves: leaves
                    .iter()
                    .map(|(&sender_idx, leaf)| WireLeaf {
                        canonical: leaf.canonical_bytes(),
                        sender_idx,
                    })
                    .collect(),
                blobs: Vec::new(),
            },
            Message::PushDone {
                head_b3_hex: leaves[&head].hash().to_hex(),
            },
        ]
    }

    /// A slow or stalled peer must not keep anyone else out of the
    /// repository: whenever the server is on the network, it is unlocked.
    #[test]
    fn the_repository_is_never_locked_while_on_the_network() {
        let (from_dir, to_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let from = seeded_repo(from_dir.path(), true);
        let to = Mutex::new(seeded_repo(to_dir.path(), false));

        let mut inbox = push_messages(&from);
        inbox.extend([
            Message::ListTimelines,
            Message::ListSeals {
                timeline: "peers/me/main".into(),
            },
            Message::WantTimeline {
                timeline: "peers/me/main".into(),
                have: vec![],
            },
            Message::WantTimeline {
                timeline: "nosuch".into(),
                have: vec![],
            },
        ]);
        let mut chan = watched(inbox, |_| {
            assert!(to.try_lock().is_ok(), "locked while on the network");
        });
        let mut landings = Vec::new();
        serve_connection(&to, &mut chan, "me", &mut |repo, landed| {
            // The head is already where the push put it.
            landings.push((landed.to_string(), repo.get_timeline_head(landed).unwrap()));
        })
        .unwrap();
        assert!(matches!(chan.inner.outbox[0], Message::PushAccepted { .. }));
        assert_eq!(landings, [("peers/me/main".to_string(), Some(0))]);
        assert!(matches!(
            chan.inner.outbox.last(),
            Some(Message::Error { .. })
        ));
    }

    /// A push that dies partway leaves nothing behind, except what someone
    /// else sealed in the meantime out of the same content.
    #[test]
    fn a_dropped_push_leaves_nothing_but_what_others_sealed() {
        use crate::cas::Cas;
        for sealed_meanwhile in [false, true] {
            let (from_dir, to_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let from = seeded_repo(from_dir.path(), true);
            let to = Mutex::new(seeded_repo(to_dir.path(), false));
            let tree = from.get_leaf(0).unwrap().unwrap().tree_root;

            // Everything but `PushDone`, then the peer hangs up.
            let mut inbox = push_messages(&from);
            inbox.pop();
            let mut chan = watched(inbox, |left| {
                let mut repo = to.lock().unwrap();
                if left == 0 && sealed_meanwhile && repo.commit_count() == 0 {
                    repo.commit(tree, "other <o@x>", "same files").unwrap();
                }
            });
            let mut landed = false;
            let served = serve_connection(&to, &mut chan, "me", &mut |_, _| landed = true);
            assert!(served.is_err());
            assert!(!landed);

            let repo = to.lock().unwrap();
            assert_eq!(repo.get_timeline_head("peers/me/main").unwrap(), None);
            let cas = open_cas(&repo).unwrap();
            assert_eq!(cas.has(tree).unwrap(), sealed_meanwhile);
            if sealed_meanwhile {
                verify_trees_present(&cas, &[tree]).expect("the other seal is intact");
            }
        }
    }

    /// Seals that arrived by another route while a push was under way are
    /// recognised when it lands, not landed a second time.
    #[test]
    fn a_push_recognises_seals_that_landed_while_it_was_sent() {
        let (from_dir, to_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let from = seeded_repo(from_dir.path(), true);
        let to = Mutex::new(seeded_repo(to_dir.path(), false));
        let inventory = {
            let leaf = from.get_leaf(0).unwrap().unwrap();
            Message::PushInventory {
                leaves: vec![WireLeaf {
                    canonical: leaf.canonical_bytes(),
                    sender_idx: 0,
                }],
                objects: Vec::new(),
            }
        };
        let mut inbox = push_messages(&from);
        inbox.insert(1, inventory);
        let mut nested = false;
        let mut chan = watched(inbox, |left| {
            // With only `PushDone` to come, someone else pushes the same.
            if left == 1 && !nested {
                nested = true;
                let mut other = MemChannel {
                    inbox: push_messages(&from).into(),
                    outbox: Vec::new(),
                };
                serve_connection(&to, &mut other, "other", &mut |_, _| {}).unwrap();
            }
        });
        serve_connection(&to, &mut chan, "me", &mut |_, _| {}).unwrap();

        let repo = to.lock().unwrap();
        assert_eq!(repo.commit_count(), 1);
        assert_eq!(repo.get_timeline_head("peers/me/main").unwrap(), Some(0));
        assert_eq!(repo.get_timeline_head("peers/other/main").unwrap(), Some(0));
    }

    /// The protocol must run over a carrier that is neither TCP nor Noise.
    /// If this compiles and passes, SSH and HTTPS are new `MessageChannel`
    /// impls rather than a second copy of the request loop.
    #[test]
    fn serve_connection_runs_over_a_non_noise_carrier() {
        use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};

        let dir = tempfile::tempdir().unwrap();
        crate::forge::forge(dir.path()).unwrap();
        {
            let cas = crate::cas::FileCas::new(dir.path().join(".ivaldi/objects")).unwrap();
            let store = FsStore::new(&cas);
            let (blob, _) = store.put_blob(b"over some other carrier").unwrap();
            let tree = store
                .put_tree(vec![Entry {
                    name: "f.txt".into(),
                    mode: MODE_FILE,
                    kind: NodeKind::Blob,
                    hash: blob,
                }])
                .unwrap();
            let mut repo = crate::repo::Repo::open(dir.path()).unwrap();
            repo.commit(tree, "tester <t@x>", "seed").unwrap();
        }

        let repo = Mutex::new(crate::repo::Repo::open(dir.path()).unwrap());
        let mut chan = MemChannel {
            inbox: std::collections::VecDeque::from([Message::ListTimelines]),
            outbox: Vec::new(),
        };
        serve_connection(&repo, &mut chan, "tester", &mut |_, _| {}).unwrap();

        match chan.outbox.as_slice() {
            [Message::Timelines { names }] => {
                assert!(names.iter().any(|n| n == "main"), "got {:?}", names)
            }
            other => panic!("expected one Timelines reply, got {:?}", other),
        }
    }

    #[test]
    fn transfer_set_includes_every_chunk_of_a_large_file() {
        use crate::fsmerkle::{Entry, FsStore, MODE_FILE, NodeKind};
        let cas = crate::cas::MemoryCas::with_chunked_files();
        let store = FsStore::new(&cas);
        let content: Vec<u8> = (0..crate::filechunk::CHUNKED_FILE_THRESHOLD as usize + 10)
            .map(|i| (i % 253) as u8 ^ (i >> 20) as u8)
            .collect();
        let (big, _) = store.put_blob(&content).unwrap();
        let root = store
            .put_tree(vec![Entry {
                name: "big.bin".into(),
                mode: MODE_FILE,
                kind: NodeKind::Blob,
                hash: big,
            }])
            .unwrap();

        let mut seen = BTreeSet::new();
        let mut out = BTreeSet::new();
        collect_objects_from_tree(&store, root, &mut seen, &mut out).unwrap();
        // Tree node + chunk root + 5 leaves: everything the CAS holds.
        assert_eq!(out.len(), cas.len());
        assert_eq!(out.len(), 7);
    }

    #[test]
    fn peer_speaking_an_older_protocol_is_refused_at_hello() {
        // A v3 binary predates chunked files: it would land them and then fail
        // to materialize. It must be turned away before any object moves.
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            Channel::accept(stream, &server_id)
        });

        let stream = TcpStream::connect(addr).unwrap();
        let noise = handshake_initiator(&stream, &client_id).unwrap();
        let remote_static = extract_remote_static(&noise).unwrap();
        let mut old_peer = Channel {
            stream,
            noise,
            remote_static,
            remote_repo: String::new(),
            remote_owner: String::new(),
            remote_features: Vec::new(),
        };
        old_peer
            .send(&Message::Hello {
                version: crate::p2p_proto::PROTOCOL_VERSION - 1,
                repo: String::new(),
                owner: String::new(),
                features: Vec::new(),
            })
            .unwrap();

        let refused = server.join().unwrap().err().expect("old peer accepted");
        assert!(
            refused.to_string().contains("upgrade the older peer"),
            "{refused}"
        );
    }
}
