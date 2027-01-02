// Maré: download pieces over HTTP from the torrent's own web servers (BEP 19, "url-list").
//
// Each worker behaves like one more peer: it acquires a piece from the PieceTracker, fetches it with
// range requests, and stores it through the same path as pieces received from peers. All requests go
// through the session's HTTP client, so they are bound to `bind_device_name` just like tracker requests,
// and everything stops with the torrent's cancellation token.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use bencode::BencodeValue;
use buffers::ByteBuf;
use librqbit_core::{constants::CHUNK_SIZE, lengths::ValidPieceIndex};
use parking_lot::Mutex;
use peer_binary_protocol::Piece;
use librqbit_dualstack_sockets::BindDevice;
use reqwest::{StatusCode, header::RANGE, redirect::Policy};
use sha1w::{ISha1, Sha1};
use std::sync::atomic::Ordering;
use tracing::{debug, debug_span};
use url::Url;

use super::{AtomicPeerCounters, TorrentStateLive, TorrentStateLocked, store_chunk};
use crate::{
    Error,
    piece_tracker::{AcquireRequest, AcquireResult},
    torrent_state::TorrentMetadata,
    type_aliases::PeerHandle,
};

const WORKERS: u16 = 3;
/// A piece the servers don't have, or have with other contents, is left to peers after this many tries.
const MAX_BAD_TRIES: u8 = 2;
const HEADERS_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(120);

/// Reads "url-list", which is either a string or a list of strings.
pub(crate) fn parse_url_list(torrent_bytes: &[u8]) -> Vec<Url> {
    let Ok(BencodeValue::Dict(root)) = bencode::dyn_from_bytes::<ByteBuf>(torrent_bytes) else {
        return Vec::new();
    };
    let values = match root.get(&ByteBuf(b"url-list")) {
        Some(BencodeValue::List(l)) => l.iter().collect(),
        Some(v) => vec![v],
        None => return Vec::new(),
    };
    values
        .into_iter()
        .filter_map(|v| match v {
            BencodeValue::Bytes(b) => Url::parse(std::str::from_utf8(b.as_ref()).ok()?.trim()).ok(),
            _ => None,
        })
        .filter(allowed)
        .collect()
}

pub(crate) fn is_local_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            // 100.64.0.0/10 is used by VPNs such as Tailscale to reach the person's other machines.
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || a == 0
                || (a == 100 && b & 0xc0 == 64)
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
        }
    }
}

fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_local_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_local_ip(ip.into()),
        _ => false,
    }
}

/// The torrent's author picks these URLs. Don't let them craft requests to services
/// on this computer or local network: plain file paths only, no query strings.
/// Names that lead there are refused when resolved (`PublicDns`).
fn allowed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && !(is_local(url) && url.query().is_some())
}

/// HTTP trackers are also picked by the torrent's author, and the announce adds its own query string.
/// A tracker on the local network is only accepted at the usual path.
pub(crate) fn tracker_allowed(url: &Url) -> bool {
    !matches!(url.scheme(), "http" | "https")
        || (allowed(url) && (!is_local(url) || url.path() == "/announce"))
}

/// The same rule for what only shows up during the request: redirects and name resolution.
pub(crate) fn keep_out_of_local_network(
    builder: reqwest::ClientBuilder,
    device: Option<BindDevice>,
) -> reqwest::ClientBuilder {
    builder
        .dns_resolver(PublicDns(device))
        .redirect(Policy::custom(|a| {
            let from_local = a.previous().last().is_some_and(is_local);
            if a.previous().len() >= 10 {
                a.error("too many redirects")
            } else if !allowed(a.url()) || (is_local(a.url()) && !from_local) {
                a.error("redirect to the local network")
            } else {
                a.follow()
            }
        }))
}

struct PublicDns(Option<BindDevice>);

impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let device = self.0.clone();
        Box::pin(async move {
            let mut addrs: Vec<SocketAddr> = match device {
                Some(d) => BindDevice::lookup_host(Some(&d), name.as_str(), 0)
                    .await?
                    .into_iter()
                    .collect(),
                None => tokio::net::lookup_host((name.as_str(), 0)).await?.collect(),
            };
            addrs.retain(|a| !is_local_ip(a.ip()));
            if addrs.is_empty() {
                return Err("the name leads to the local network".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Address of one file of the torrent, as defined by BEP 19.
fn file_url(base: &Url, meta: &TorrentMetadata, file_id: usize) -> Option<Url> {
    let multi_file = meta.info.info().files.is_some();
    if !multi_file && !base.path().ends_with('/') {
        return Some(base.clone());
    }
    let mut url = base.clone();
    let details = meta.info.iter_file_details().nth(file_id)?;
    let mut segments = url.path_segments_mut().ok()?;
    segments.pop_if_empty();
    if multi_file {
        segments.push(&meta.info.name()?);
    }
    for part in details.filename.iter_components() {
        segments.push(&part);
    }
    drop(segments);
    Some(url)
}

enum FetchError {
    /// This server can't provide the piece, no matter how many times we ask.
    Bad(String),
    /// Network problem or overloaded server: try again later.
    Temporary(String),
    Fatal(Error),
}

impl From<Error> for FetchError {
    fn from(e: Error) -> Self {
        FetchError::Fatal(e)
    }
}

impl From<reqwest::Error> for FetchError {
    fn from(e: reqwest::Error) -> Self {
        FetchError::Temporary(e.to_string())
    }
}

#[derive(Default)]
struct BadPieces(Mutex<HashMap<ValidPieceIndex, u8>>);

impl BadPieces {
    fn is_bad(&self, p: ValidPieceIndex) -> bool {
        self.0.lock().get(&p).is_some_and(|n| *n >= MAX_BAD_TRIES)
    }

    fn add(&self, p: ValidPieceIndex) {
        *self.0.lock().entry(p).or_default() += 1;
    }
}

impl TorrentStateLive {
    pub(super) fn spawn_webseeds(self: &Arc<Self>, client: &reqwest::Client) {
        if self.metadata.webseeds.is_empty() {
            return;
        }
        let bad = Arc::new(BadPieces::default());
        for worker in 0..WORKERS {
            self.spawn(
                debug_span!(parent: self.shared.span.clone(), "webseed", worker),
                format!("[{}]webseed", self.shared.id),
                self.clone().task_webseed(worker, client.clone(), bad.clone()),
            );
        }
    }

    async fn task_webseed(
        self: Arc<Self>,
        worker: u16,
        client: reqwest::Client,
        bad: Arc<BadPieces>,
    ) -> crate::Result<()> {
        // Not a real address: it only identifies who owns the piece.
        let handle = SocketAddr::from((Ipv4Addr::UNSPECIFIED, worker));
        let counters = AtomicPeerCounters::default();
        let mut server = worker as usize;
        let mut failures = 0u32;
        loop {
            let Some(piece) = self.acquire_webseed_piece(handle, &bad)? else {
                tokio::time::sleep(IDLE).await;
                continue;
            };
            let base = &self.metadata.webseeds[server % self.metadata.webseeds.len()];
            let result = match self.fetch_piece(&client, base, piece).await {
                Ok(data) => self.store_piece(handle, &counters, piece, &data).await,
                Err(e) => Err(e),
            };
            let Err(e) = result else {
                failures = 0;
                continue;
            };

            self.lock_write("webseed_release")
                .get_pieces_mut()?
                .release_pieces_owned_by(handle);
            self.new_pieces_notify.notify_waiters();
            server += 1;
            match e {
                FetchError::Bad(e) => {
                    debug!(%base, ?piece, "webseed can't provide the piece: {e}");
                    bad.add(piece);
                }
                FetchError::Temporary(e) => {
                    failures += 1;
                    debug!(%base, failures, "webseed failed: {e}");
                    let wait = IDLE * 2u32.saturating_pow(failures.min(10) - 1);
                    tokio::time::sleep(wait.min(MAX_BACKOFF)).await;
                }
                FetchError::Fatal(e) => return Err(e),
            }
        }
    }

    fn acquire_webseed_piece(
        &self,
        handle: PeerHandle,
        bad: &BadPieces,
    ) -> crate::Result<Option<ValidPieceIndex>> {
        let mut g = self.lock_write("acquire_webseed_piece");
        let TorrentStateLocked {
            pieces,
            file_priorities,
            ..
        } = &mut **g;
        let pieces = pieces.as_mut().ok_or(Error::ChunkTrackerEmpty)?;
        let result = pieces.acquire_piece(AcquireRequest {
            peer: handle,
            // Without an average time it never steals from peers.
            peer_avg_time: None,
            priority_pieces: self.streams.iter_next_pieces(&self.lengths),
            file_priorities,
            file_infos: &self.metadata.file_infos,
            peer_has_piece: |p| !bad.is_bad(p),
            can_steal: |_| false,
        });
        Ok(match result {
            AcquireResult::Reserved(p) => Some(p),
            _ => None,
        })
    }

    async fn fetch_piece(
        &self,
        client: &reqwest::Client,
        base: &Url,
        piece: ValidPieceIndex,
    ) -> Result<Vec<u8>, FetchError> {
        let start = self.lengths.piece_offset(piece);
        let end = start + self.lengths.piece_length(piece) as u64;
        #[allow(clippy::cast_possible_truncation)]
        let mut data = Vec::with_capacity((end - start) as usize);
        for (file_id, fi) in self.metadata.file_infos.iter().enumerate() {
            let from = start.max(fi.offset_in_torrent);
            let to = end.min(fi.offset_in_torrent + fi.len);
            if from >= to {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let expected = data.len() + (to - from) as usize;
            if fi.attrs.padding {
                data.resize(expected, 0);
                continue;
            }
            let url = file_url(base, &self.metadata, file_id)
                .ok_or_else(|| FetchError::Bad("can't build the file URL".into()))?;
            let (first, last) = (from - fi.offset_in_torrent, to - fi.offset_in_torrent - 1);
            let request = client.get(url).header(RANGE, format!("bytes={first}-{last}"));
            let mut response = tokio::time::timeout(HEADERS_TIMEOUT, request.send())
                .await
                .map_err(|_| FetchError::Temporary("timeout".into()))??;
            match response.status() {
                StatusCode::PARTIAL_CONTENT => {}
                // The server ignored the range, which only works if we wanted the whole file.
                StatusCode::OK if first == 0 && last + 1 == fi.len => {}
                s if s.is_server_error()
                    || s == StatusCode::TOO_MANY_REQUESTS
                    || s == StatusCode::REQUEST_TIMEOUT =>
                {
                    return Err(FetchError::Temporary(format!("HTTP {s}")));
                }
                s => return Err(FetchError::Bad(format!("HTTP {s}"))),
            }
            while let Some(part) = tokio::time::timeout(READ_TIMEOUT, response.chunk())
                .await
                .map_err(|_| FetchError::Temporary("timeout".into()))??
            {
                if data.len() + part.len() > expected {
                    return Err(FetchError::Bad("the server sent more data than asked".into()));
                }
                self.account_webseed_bytes(part.len()).await?;
                data.extend_from_slice(&part);
            }
            if data.len() != expected {
                return Err(FetchError::Temporary("the response was cut short".into()));
            }
        }
        Ok(data)
    }

    /// Applies speed limits and counts the bytes for the download speed.
    async fn account_webseed_bytes(&self, len: usize) -> crate::Result<()> {
        let mut left = u32::try_from(len).unwrap_or(u32::MAX);
        while let Some(n) = NonZeroU32::new(left.min(CHUNK_SIZE)) {
            self.ratelimits.prepare_for_download(n).await?;
            if let Some(session) = self.shared.session.upgrade() {
                session.ratelimits.prepare_for_download(n).await?;
            }
            left -= n.get();
        }
        for counter in [&self.stats.fetched_bytes, &self.session_stats.counters.fetched_bytes] {
            counter.fetch_add(len as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn store_piece(
        &self,
        handle: PeerHandle,
        counters: &AtomicPeerCounters,
        piece: ValidPieceIndex,
        data: &[u8],
    ) -> Result<(), FetchError> {
        self.shared
            .spawner
            .block_in_place_with_semaphore(|| {
                // Checked before writing: files on the server may have changed since the torrent was made.
                let mut h = Sha1::new();
                h.update(data);
                if self.metadata.info.info().compare_hash(piece.get(), h.finish()) != Some(true) {
                    return Err(FetchError::Bad("checksum mismatch".into()));
                }
                for chunk in self.lengths.iter_chunk_infos(piece) {
                    let begin = chunk.offset as usize;
                    let block = &data[begin..begin + chunk.size as usize];
                    let message = Piece::from_data(piece.get(), chunk.offset, block);
                    store_chunk(self, handle, counters, &message, &chunk)
                        .map_err(|e| FetchError::Temporary(format!("{e:#}")))?;
                }
                Ok(())
            })
            .await
    }
}
