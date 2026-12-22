//! Ponte entre a interface (síncrona) e o librqbit (assíncrono, tokio).
//!
//! A interface chama métodos simples (`resolve`, `add`, `pause`...) que disparam
//! tarefas no runtime; os resultados voltam como `EngineEvent` por um canal.
//! O estado dos torrents é lido direto da sessão a cada quadro (`snapshot`).

use std::{
    collections::HashMap,
    net::{Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, mpsc},
    time::Duration,
};

use eframe::egui;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListenerOptions, Magnet, ManagedTorrent,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash,
    limits::LimitsConfig,
};

use tokio::sync::watch;

use crate::{
    settings::{Settings, data_dir},
    vpn::{self, Adaptador},
};

/// Quanto tempo esperar pelas informações de um magnet antes de desistir.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(180);

/// De quanto em quanto tempo conferir se a VPN continua no ar (ou tentar iniciar de novo).
const INTERVALO_REDE: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------- origem

#[derive(Clone, Debug)]
pub enum Source {
    Magnet(String),
    Url(String),
    File(PathBuf),
}

impl Source {
    /// Entende um texto colado ou um caminho: magnet, URL, arquivo .torrent ou info-hash.
    pub fn parse(text: &str) -> Option<Source> {
        let t = text.trim().trim_matches('"').trim();
        if t.is_empty() {
            return None;
        }
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("magnet:?") {
            return Some(Source::Magnet(t.to_string()));
        }
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(Source::Url(t.to_string()));
        }
        let is_hash = (t.len() == 40 && t.chars().all(|c| c.is_ascii_hexdigit()))
            || (t.len() == 32 && t.chars().all(|c| c.is_ascii_alphanumeric()));
        if is_hash && !Path::new(t).exists() {
            return Some(Source::Magnet(format!("magnet:?xt=urn:btih:{t}")));
        }
        let p = PathBuf::from(t);
        if p.is_file() && lower.ends_with(".torrent") {
            return Some(Source::File(p));
        }
        None
    }

    /// Nome provisório para mostrar enquanto as informações chegam.
    pub fn label(&self) -> String {
        match self {
            Source::Magnet(m) => Magnet::parse(m)
                .ok()
                .and_then(|m| m.name)
                .unwrap_or_else(|| "Link magnet".into()),
            Source::Url(u) => u.rsplit('/').next().unwrap_or(u).to_string(),
            Source::File(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }
}

// ---------------------------------------------------------------- tipos públicos

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub index: usize,
    pub path: String,
    pub len: u64,
    pub selected: bool,
}

/// Informações do torrent já resolvidas, prontas para o usuário escolher os arquivos.
#[derive(Clone)]
pub struct Resolved {
    pub name: String,
    pub files: Vec<FileEntry>,
    /// Nome da subpasta que o torrent cria (torrents com vários arquivos).
    pub subfolder: Option<String>,
    torrent_bytes: Vec<u8>,
    peers: Vec<SocketAddr>,
    trackers: Vec<String>,
}

pub enum EngineEvent {
    Ready,
    StartFailed(String),
    Resolved { req: u64, result: Result<Resolved, String> },
    AlreadyAdded { req: u64, name: String },
    Added { name: String },
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Checking,
    Downloading,
    Seeding,
    Done,
    Paused,
    Error,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub id: usize,
    pub name: String,
    pub status: Status,
    pub error: Option<String>,
    pub progress: f32,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub down_bps: f64,
    pub up_bps: f64,
    pub eta_secs: Option<u64>,
    pub peers: u32,
    pub seeds: u32,
    pub uploaded: u64,
    pub finished: bool,
    /// O que abrir no Explorer: a pasta do torrent ou o arquivo único.
    pub open_path: PathBuf,
    pub folder: PathBuf,
    pub info_hash: String,
}

impl Row {
    pub fn ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            self.uploaded as f32 / self.total_bytes as f32
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct Totals {
    pub down_bps: f64,
    pub up_bps: f64,
    pub peers: u32,
    pub dht_nodes: usize,
}

/// Por onde o tráfego de torrent está saindo.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum EstadoRede {
    Iniciando,
    /// Sem VPN obrigatória: usa a rede normal do computador.
    Livre,
    /// Todo o tráfego de torrent preso a este adaptador.
    Vpn(Adaptador),
    /// A VPN escolhida não está no ar: o motor fica parado.
    SemVpn(String),
}

// ---------------------------------------------------------------- engine

pub struct Engine {
    rt: tokio::runtime::Runtime,
    session: Arc<RwLock<Option<Arc<Session>>>>,
    tx: mpsc::Sender<EngineEvent>,
    rx: mpsc::Receiver<EngineEvent>,
    ctx: egui::Context,
    resolving: HashMap<u64, tokio::task::JoinHandle<()>>,
    pub port: Option<u16>,
    port_slot: Arc<RwLock<Option<u16>>>,
    rede: Arc<RwLock<EstadoRede>>,
    limits: Arc<RwLock<LimitsConfig>>,
    vpn_tx: watch::Sender<Option<String>>,
}

impl Engine {
    pub fn start(ctx: egui::Context, settings: &Settings) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("mare-rt")
            .build()
            .expect("não foi possível iniciar o runtime");

        let (tx, rx) = mpsc::channel();
        let session: Arc<RwLock<Option<Arc<Session>>>> = Default::default();
        let port_slot: Arc<RwLock<Option<u16>>> = Default::default();
        let rede = Arc::new(RwLock::new(EstadoRede::Iniciando));
        let limits = Arc::new(RwLock::new(limits_config(
            settings.limite_download_kbps,
            settings.limite_upload_kbps,
        )));
        let (vpn_tx, vpn_rx) = watch::channel(settings.vpn_adaptador.clone());

        rt.spawn(
            Supervisor {
                session: session.clone(),
                port_slot: port_slot.clone(),
                rede: rede.clone(),
                limits: limits.clone(),
                tx: tx.clone(),
                ctx: ctx.clone(),
                downloads: settings.pasta_downloads.clone(),
                port: settings.porta,
            }
            .run(vpn_rx),
        );

        Self {
            rt,
            session,
            tx,
            rx,
            ctx,
            resolving: HashMap::new(),
            port: None,
            port_slot,
            rede,
            limits,
            vpn_tx,
        }
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.read().unwrap().clone()
    }

    /// Troca o adaptador obrigatório (None = qualquer rede). O motor reinicia sozinho.
    pub fn set_vpn(&self, adaptador: Option<String>) {
        self.vpn_tx.send_if_modified(|atual| {
            let mudou = *atual != adaptador;
            *atual = adaptador;
            mudou
        });
    }

    pub fn rede(&self) -> EstadoRede {
        self.rede.read().unwrap().clone()
    }

    pub fn is_ready(&self) -> bool {
        self.session.read().unwrap().is_some()
    }

    pub fn poll_events(&mut self) -> Vec<EngineEvent> {
        self.port = *self.port_slot.read().unwrap();
        let events: Vec<_> = self.rx.try_iter().collect();
        for e in &events {
            if let EngineEvent::Resolved { req, .. } | EngineEvent::AlreadyAdded { req, .. } = e {
                self.resolving.remove(req);
            }
        }
        events
    }

    /// Busca as informações do torrent (lista de arquivos) sem começar o download.
    pub fn resolve(&mut self, req: u64, source: Source) {
        let session_slot = self.session.clone();
        let rede = self.rede.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let handle = self.rt.spawn(async move {
            let send = |ev| {
                let _ = tx.send(ev);
                ctx.request_repaint();
            };
            // A sessão pode ainda estar subindo: espera um pouco.
            let mut session = None;
            for _ in 0..100 {
                if matches!(*rede.read().unwrap(), EstadoRede::SemVpn(_)) {
                    break;
                }
                if let Some(s) = session_slot.read().unwrap().clone() {
                    session = Some(s);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let Some(session) = session else {
                let sem_vpn = matches!(*rede.read().unwrap(), EstadoRede::SemVpn(_));
                let msg = if sem_vpn { SEM_VPN } else { "O motor de torrent não iniciou." };
                send(EngineEvent::Resolved { req, result: Err(msg.into()) });
                return;
            };

            let mut trackers = Vec::new();
            let add = match &source {
                Source::Magnet(m) => {
                    if let Ok(mg) = Magnet::parse(m) {
                        trackers = mg.trackers.clone();
                    }
                    AddTorrent::from_url(m.clone())
                }
                Source::Url(u) => AddTorrent::from_url(u.clone()),
                Source::File(p) => match tokio::fs::read(p).await {
                    Ok(b) => AddTorrent::from_bytes(b),
                    Err(e) => {
                        send(EngineEvent::Resolved {
                            req,
                            result: Err(format!("Não consegui ler o arquivo: {e}")),
                        });
                        return;
                    }
                },
            };

            let opts = AddTorrentOptions {
                list_only: true,
                ..Default::default()
            };
            // Se o motor parar no meio (VPN caiu ou foi trocada), a busca para junto: ela não
            // pode continuar por uma sessão antiga.
            let parou = session.cancellation_token().clone();
            let res = tokio::select! {
                biased;
                _ = parou.cancelled() => {
                    send(EngineEvent::Resolved {
                        req,
                        result: Err("A conexão mudou durante a busca. Tente de novo.".into()),
                    });
                    return;
                }
                r = tokio::time::timeout(RESOLVE_TIMEOUT, session.add_torrent(add, Some(opts))) => r,
            };
            let ev = match res {
                Err(_) => EngineEvent::Resolved {
                    req,
                    result: Err("Ninguém respondeu com as informações desse torrent. \
                                 Pode não haver ninguém compartilhando agora."
                        .into()),
                },
                Ok(Err(e)) => EngineEvent::Resolved {
                    req,
                    result: Err(friendly_error(&e)),
                },
                Ok(Ok(AddTorrentResponse::AlreadyManaged(_, h)))
                | Ok(Ok(AddTorrentResponse::Added(_, h))) => EngineEvent::AlreadyAdded {
                    req,
                    name: h.name().unwrap_or_else(|| "Esse torrent".into()),
                },
                Ok(Ok(AddTorrentResponse::ListOnly(r))) => {
                    let selected_only = r.only_files.clone();
                    let files = r
                        .info
                        .iter_file_details()
                        .enumerate()
                        .filter(|(_, fd)| !fd.attrs().padding)
                        .map(|(i, fd)| FileEntry {
                            index: i,
                            path: fd.filename.to_pathbuf().to_string_lossy().into_owned(),
                            len: fd.len,
                            selected: selected_only.as_ref().is_none_or(|s| s.contains(&i)),
                        })
                        .collect::<Vec<_>>();
                    let name = r
                        .info
                        .name()
                        .map(|n| n.into_owned())
                        .unwrap_or_else(|| source.label());
                    // Quando o librqbit decide criar uma subpasta, o nome dela é o último
                    // componente da pasta de saída que ele calculou.
                    let has_dir = r.info.iter_file_details().count() > 1
                        || r.info.info().files.is_some();
                    let subfolder = if has_dir {
                        r.output_folder
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    EngineEvent::Resolved {
                        req,
                        result: Ok(Resolved {
                            name,
                            files,
                            subfolder,
                            torrent_bytes: r.torrent_bytes.to_vec(),
                            peers: r.seen_peers,
                            trackers,
                        }),
                    }
                }
            };
            send(ev);
        });
        self.resolving.insert(req, handle);
    }

    pub fn cancel_resolve(&mut self, req: u64) {
        if let Some(h) = self.resolving.remove(&req) {
            h.abort();
        }
    }

    /// Começa o download com os arquivos escolhidos.
    pub fn add(&self, r: Resolved, folder: PathBuf, paused: bool) {
        let Some(session) = self.session() else {
            let _ = self.tx.send(EngineEvent::Error(format!("Não deu para adicionar “{}”: {SEM_VPN}", r.name)));
            return;
        };
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            let selected: Vec<usize> = r.files.iter().filter(|f| f.selected).map(|f| f.index).collect();
            let all = selected.len() == r.files.len();
            let output = match &r.subfolder {
                Some(sub) => folder.join(sub),
                None => folder,
            };
            let opts = AddTorrentOptions {
                paused,
                only_files: if all { None } else { Some(selected) },
                output_folder: Some(output.to_string_lossy().into_owned()),
                overwrite: true,
                initial_peers: (!r.peers.is_empty()).then(|| r.peers.clone()),
                trackers: (!r.trackers.is_empty()).then(|| r.trackers.clone()),
                ..Default::default()
            };
            let ev = match session
                .add_torrent(AddTorrent::from_bytes(r.torrent_bytes.clone()), Some(opts))
                .await
            {
                Ok(_) => EngineEvent::Added { name: r.name.clone() },
                Err(e) => EngineEvent::Error(format!("Não deu para adicionar “{}”: {}", r.name, friendly_error(&e))),
            };
            let _ = tx.send(ev);
            ctx.request_repaint();
        });
    }

    fn with_handle(
        &self,
        id: usize,
        f: impl FnOnce(Arc<Session>, Arc<ManagedTorrent>) -> futures_like::BoxFut + Send + 'static,
    ) {
        let Some(session) = self.session() else { return };
        let Some(handle) = session.get(TorrentIdOrHash::Id(id)) else { return };
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            if let Err(e) = f(session, handle).await {
                let _ = tx.send(EngineEvent::Error(friendly_error(&e)));
            }
            ctx.request_repaint();
        });
    }

    pub fn pause(&self, id: usize) {
        self.with_handle(id, |s, h| Box::pin(async move { s.pause(&h).await }));
    }

    pub fn resume(&self, id: usize) {
        self.with_handle(id, |s, h| Box::pin(async move { s.unpause(&h).await }));
    }

    pub fn delete(&self, id: usize, delete_files: bool) {
        self.with_handle(id, move |s, _h| {
            Box::pin(async move { s.delete(TorrentIdOrHash::Id(id), delete_files).await })
        });
    }

    pub fn set_limits(&self, down_kbps: u32, up_kbps: u32) {
        let cfg = limits_config(down_kbps, up_kbps);
        *self.limits.write().unwrap() = cfg;
        if let Some(s) = self.session() {
            s.ratelimits.set_download_bps(cfg.download_bps);
            s.ratelimits.set_upload_bps(cfg.upload_bps);
        }
    }

    pub fn snapshot(&self) -> (Vec<Row>, Totals) {
        let Some(session) = self.session() else {
            return (Vec::new(), Totals::default());
        };
        let mut rows: Vec<Row> = session.with_torrents(|it| it.map(|(id, h)| make_row(id, h)).collect());
        rows.sort_by_key(|r| std::cmp::Reverse(r.id));

        let st = session.stats_snapshot();
        let totals = Totals {
            down_bps: st.download_speed.as_bytes() as f64,
            up_bps: st.upload_speed.as_bytes() as f64,
            peers: st.peers.live,
            dht_nodes: session
                .get_dht()
                .map(|d| {
                    let s = d.stats();
                    s.routing_table_size + s.routing_table_size_v6
                })
                .unwrap_or(0),
        };
        (rows, totals)
    }

    /// Pausa tudo e dá tempo para o librqbit salvar o estado.
    pub fn shutdown(&self) {
        if let Some(s) = self.session() {
            self.rt.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), s.stop()).await;
            });
        }
    }
}

const SEM_VPN: &str = "A VPN escolhida não está conectada. Conecte a VPN e tente de novo.";

/// Mantém a sessão do librqbit de acordo com a rede: inicia, para quando a VPN cai e
/// reinicia quando ela volta (ou volta com outro endereço).
struct Supervisor {
    session: Arc<RwLock<Option<Arc<Session>>>>,
    port_slot: Arc<RwLock<Option<u16>>>,
    rede: Arc<RwLock<EstadoRede>>,
    limits: Arc<RwLock<LimitsConfig>>,
    tx: mpsc::Sender<EngineEvent>,
    ctx: egui::Context,
    downloads: PathBuf,
    port: u16,
}

impl Supervisor {
    async fn run(self, mut vpn_rx: watch::Receiver<Option<String>>) {
        let _ = tokio::fs::create_dir_all(&self.downloads).await;
        let mut ultimo_erro: Option<String> = None;
        loop {
            let exigida = vpn_rx.borrow_and_update().clone();
            let desejada = match exigida {
                None => EstadoRede::Livre,
                Some(nome) => match vpn::encontrar(&nome) {
                    Some(a) => EstadoRede::Vpn(a),
                    None => EstadoRede::SemVpn(nome),
                },
            };

            if *self.rede.read().unwrap() != desejada {
                *self.rede.write().unwrap() = desejada.clone();
                self.parar().await;
                ultimo_erro = None;
                self.ctx.request_repaint();
            }
            let parada = self.session.read().unwrap().is_none();
            if parada && !matches!(desejada, EstadoRede::SemVpn(_)) {
                match self.iniciar(&desejada).await {
                    Ok(()) => {
                        ultimo_erro = None;
                        let _ = self.tx.send(EngineEvent::Ready);
                    }
                    Err(e) => {
                        let e = format!("{e:#}");
                        if ultimo_erro.as_ref() != Some(&e) {
                            let _ = self.tx.send(EngineEvent::StartFailed(e.clone()));
                            ultimo_erro = Some(e);
                        }
                    }
                }
                self.ctx.request_repaint();
            }

            tokio::select! {
                r = vpn_rx.changed() => if r.is_err() { return },
                _ = tokio::time::sleep(INTERVALO_REDE) => {}
            }
        }
    }

    async fn parar(&self) {
        *self.port_slot.write().unwrap() = None;
        let antiga = self.session.write().unwrap().take();
        if let Some(s) = antiga {
            s.stop().await;
        }
    }

    async fn iniciar(&self, rede: &EstadoRede) -> anyhow::Result<()> {
        let adaptador = match rede {
            EstadoRede::Vpn(a) => Some(a.nome.as_str()),
            _ => None,
        };
        let limits = *self.limits.read().unwrap();
        // Tenta a porta escolhida; se estiver ocupada, deixa o sistema escolher uma.
        let nova = |port| {
            Session::new_with_opts(self.downloads.clone(), session_options(port, limits, adaptador))
        };
        let mut result = nova(self.port).await;
        if result.is_err() && self.port != 0 {
            result = nova(0).await;
        }
        let s = result?;
        // Os limites podem ter mudado enquanto a sessão subia.
        let limits = *self.limits.read().unwrap();
        s.ratelimits.set_download_bps(limits.download_bps);
        s.ratelimits.set_upload_bps(limits.upload_bps);
        *self.port_slot.write().unwrap() = s.announce_port();
        *self.session.write().unwrap() = Some(s);
        Ok(())
    }
}

mod futures_like {
    pub type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>;
}

/// Com `adaptador`, tudo que é torrent (pares, DHT e trackers) sai só por ele, em IPv4.
/// UPnP e a busca de pares na rede local ficam desligados, porque são da rede de fora da VPN.
fn session_options(port: u16, limits: LimitsConfig, adaptador: Option<&str>) -> SessionOptions {
    SessionOptions {
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(data_dir().join("sessao")),
        }),
        listen: Some(ListenerOptions {
            listen_addr: (Ipv6Addr::UNSPECIFIED, port).into(),
            enable_upnp_port_forwarding: adaptador.is_none(),
            ipv4_only: adaptador.is_some(),
            ..Default::default()
        }),
        bind_device_name: adaptador.map(str::to_owned),
        ipv4_only: adaptador.is_some(),
        disable_local_service_discovery: adaptador.is_some(),
        ratelimits: limits,
        client_name_and_version: Some(format!("Mare/{}", env!("CARGO_PKG_VERSION"))),
        ..Default::default()
    }
}

fn limits_config(down_kbps: u32, up_kbps: u32) -> LimitsConfig {
    LimitsConfig {
        download_bps: NonZeroU32::new(down_kbps.saturating_mul(1024)),
        upload_bps: NonZeroU32::new(up_kbps.saturating_mul(1024)),
    }
}

fn make_row(id: usize, h: &Arc<ManagedTorrent>) -> Row {
    let st = h.stats();
    let status = match st.state {
        TorrentStatsState::Initializing { .. } => Status::Checking,
        TorrentStatsState::Live if st.finished => Status::Seeding,
        TorrentStatsState::Live => Status::Downloading,
        TorrentStatsState::Paused if st.finished => Status::Done,
        TorrentStatsState::Paused => Status::Paused,
        TorrentStatsState::Error => Status::Error,
    };
    let (down, up, peers, seeds) = match &st.live {
        Some(l) => (
            l.download_speed.as_bytes() as f64,
            l.upload_speed.as_bytes() as f64,
            l.snapshot.peer_stats.live,
            l.snapshot.peer_stats.live_seeders,
        ),
        None => (0.0, 0.0, 0, 0),
    };
    let remaining = st.total_bytes.saturating_sub(st.progress_bytes);
    let eta = (status == Status::Downloading && down > 512.0).then(|| (remaining as f64 / down) as u64);
    let progress = if st.total_bytes > 0 {
        st.progress_bytes as f32 / st.total_bytes as f32
    } else {
        0.0
    };

    let folder = h.output_folder().to_path_buf();
    // Torrent de um arquivo só: abrir o Explorer já com o arquivo selecionado.
    let single = h
        .with_metadata(|m| (m.file_infos.len() == 1).then(|| m.file_infos[0].relative_filename.clone()))
        .ok()
        .flatten();
    let open_path = match single {
        Some(rel) => folder.join(rel),
        None => folder.clone(),
    };

    Row {
        id,
        name: h.name().unwrap_or_else(|| format!("Torrent {id}")),
        status,
        error: st.error.clone().map(|e| e.lines().next().unwrap_or_default().to_string()),
        progress,
        done_bytes: st.progress_bytes,
        total_bytes: st.total_bytes,
        down_bps: down,
        up_bps: up,
        eta_secs: eta,
        peers,
        seeds,
        uploaded: st.uploaded_bytes,
        finished: st.finished,
        open_path,
        folder,
        info_hash: h.info_hash().as_string(),
    }
}

/// Info-hash (hex) de um link magnet, para saber se ele já está na lista.
pub fn magnet_hash(text: &str) -> Option<String> {
    Magnet::parse(text.trim()).ok()?.as_id20().map(|h| h.as_string())
}

/// Deixa as mensagens de erro mais curtas e em português quando dá.
fn friendly_error(e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    let low = msg.to_lowercase();
    if low.contains("not a valid magnet") {
        "Esse link magnet não é válido.".into()
    } else if low.contains("error decoding") || low.contains("bencode") || low.contains("torrent_from_bytes") {
        "Esse arquivo não parece ser um .torrent válido.".into()
    } else if low.contains("error downloading") || low.contains("dns") || low.contains("connect") && low.contains("http") {
        format!("Não consegui baixar o .torrent: {msg}")
    } else {
        msg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esperar(engine: &mut Engine, o_que: &str, ok: impl Fn(&Engine) -> bool) {
        for _ in 0..150 {
            for ev in engine.poll_events() {
                if let EngineEvent::StartFailed(e) | EngineEvent::Error(e) = ev {
                    println!("erro do motor: {e}");
                }
            }
            if ok(engine) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("não aconteceu a tempo: {o_que} (rede: {:?})", engine.rede());
    }

    /// Torrent de um arquivo só, sem trackers.
    fn torrent_de_teste() -> Resolved {
        let mut bytes = b"d4:infod6:lengthi5e4:name5:teste12:piece lengthi16384e6:pieces20:".to_vec();
        bytes.extend([7u8; 20]);
        bytes.extend(b"ee");
        Resolved {
            name: "teste".into(),
            files: vec![FileEntry { index: 0, path: "teste".into(), len: 5, selected: true }],
            subfolder: None,
            torrent_bytes: bytes,
            peers: Vec::new(),
            trackers: Vec::new(),
        }
    }

    #[test]
    fn com_vpn_nada_sai_por_fora() {
        let o = session_options(6891, LimitsConfig::default(), Some("wg0"));
        let l = o.listen.unwrap();
        assert_eq!(o.bind_device_name.as_deref(), Some("wg0"));
        assert!(o.ipv4_only && l.ipv4_only);
        assert!(o.disable_local_service_discovery);
        assert!(!l.enable_upnp_port_forwarding);

        let o = session_options(6891, LimitsConfig::default(), None);
        assert!(o.bind_device_name.is_none() && !o.ipv4_only);
        assert!(o.listen.unwrap().enable_upnp_port_forwarding);
    }

    #[test]
    fn para_sem_vpn_e_volta_com_os_mesmos_torrents() {
        let dir = std::env::temp_dir().join(format!("mare-teste-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Só este teste usa a pasta de dados.
        unsafe { std::env::set_var("MARE_DATA_DIR", &dir) };
        let settings = Settings {
            pasta_downloads: dir.join("downloads"),
            vpn_adaptador: Some("nao-existe".into()),
            ..Default::default()
        };
        let mut e = Engine::start(egui::Context::default(), &settings);

        esperar(&mut e, "ver que falta a VPN", |e| e.rede() == EstadoRede::SemVpn("nao-existe".into()));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!e.is_ready(), "sem a VPN o motor não pode iniciar");

        e.set_vpn(None);
        esperar(&mut e, "iniciar sem VPN", |e| e.is_ready());
        e.add(torrent_de_teste(), settings.pasta_downloads.clone(), false);
        esperar(&mut e, "adicionar", |e| e.snapshot().0.iter().any(|r| r.status == Status::Downloading));

        e.set_vpn(Some("nao-existe".into()));
        esperar(&mut e, "parar", |e| !e.is_ready());
        assert!(e.snapshot().0.is_empty());

        // Com um adaptador de verdade, volta preso a ele e com o torrent rodando.
        if let Some(a) = vpn::listar().into_iter().next() {
            e.set_vpn(Some(a.nome.clone()));
            esperar(&mut e, "voltar pelo adaptador", |e| e.is_ready());
            assert_eq!(e.rede(), EstadoRede::Vpn(a));
        } else {
            e.set_vpn(None);
        }
        esperar(&mut e, "retomar", |e| e.snapshot().0.iter().any(|r| r.status == Status::Downloading));

        e.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
