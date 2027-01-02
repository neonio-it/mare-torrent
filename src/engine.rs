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
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, HostResolver, ListenerOptions, Magnet, ManagedTorrent,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash,
    limits::LimitsConfig,
};

use tokio::{sync::watch, task::JoinSet};

use crate::{
    busca::{self, Fonte, Resultado},
    rede::{self, IpVisivel, SEM_VPN, Saida},
    settings::{PORTA_PADRAO, Settings, data_dir},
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
    /// Resultado de busca que está no servidor da própria fonte (ver `busca::abrir`).
    DaFonte { url: String, titulo: String },
    /// Conteúdo de um .torrent já baixado.
    Bytes { nome: String, bytes: Vec<u8> },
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
            Source::DaFonte { titulo: n, .. } | Source::Bytes { nome: n, .. } => n.clone(),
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

impl Resolved {
    /// Pasta onde os arquivos vão ficar, contando a subpasta do torrent.
    pub fn output_folder(&self, folder: &Path) -> PathBuf {
        match &self.subfolder {
            Some(sub) => folder.join(sub),
            None => folder.to_path_buf(),
        }
    }
}

pub enum EngineEvent {
    Ready,
    StartFailed(String),
    Resolved { req: u64, result: Result<Resolved, String> },
    AlreadyAdded { req: u64, name: String },
    Added { name: String },
    /// Limites trocados por fora da janela (assistente via MCP).
    LimitsChanged { down_kbps: u32, up_kbps: u32 },
    /// Uma das fontes respondeu à busca `req`.
    Encontrados { req: u64, fonte: String, result: Result<Vec<Resultado>, String> },
    FonteTestada { req: u64, result: Result<Fonte, String> },
    /// Fontes trocadas por fora da janela (assistente via MCP).
    FonteAdicionada(Fonte),
    FonteRemovida(Fonte),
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
    /// O torrent também pode ser baixado direto de um site (webseed).
    pub do_site: bool,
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
    ip: Arc<RwLock<IpVisivel>>,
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

        let ip = Arc::new(RwLock::new(IpVisivel::Conferindo));

        rt.spawn(
            Supervisor {
                session: session.clone(),
                port_slot: port_slot.clone(),
                rede: rede.clone(),
                ip: ip.clone(),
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
            ip,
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

    /// O que a internet vê. Só vale com `EstadoRede::Vpn`.
    pub fn ip_visivel(&self) -> IpVisivel {
        *self.ip.read().unwrap()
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
        let remote = self.remote();
        let handle = self.rt.spawn(async move {
            let ev = match remote.resolve(source, RESOLVE_TIMEOUT).await {
                Ok(Resolution::New(r)) => EngineEvent::Resolved { req, result: Ok(*r) },
                Ok(Resolution::Already { name, .. }) => EngineEvent::AlreadyAdded { req, name },
                Err(e) => EngineEvent::Resolved { req, result: Err(e) },
            };
            remote.send(ev);
        });
        self.resolving.insert(req, handle);
    }

    pub fn cancel_resolve(&mut self, req: u64) {
        if let Some(h) = self.resolving.remove(&req) {
            h.abort();
        }
    }

    /// Busca nas fontes; cada resposta volta como `Encontrados`.
    pub fn buscar(&self, req: u64, fontes: Vec<Fonte>, termo: String) -> tokio::task::AbortHandle {
        let remote = self.remote();
        let saida = remote.saida();
        let tarefa = self.rt.spawn(busca::buscar(fontes, termo, saida, move |fonte, result| {
            remote.send(EngineEvent::Encontrados { req, fonte, result });
        }));
        tarefa.abort_handle()
    }

    /// Confere uma fonte nova; a resposta volta como `FonteTestada`.
    pub fn testar_fonte(&self, req: u64, nome: String, url: String, chave: String) {
        let remote = self.remote();
        self.rt.spawn(async move {
            let result = busca::testar(&nome, &url, &chave, &remote.saida()).await;
            remote.send(EngineEvent::FonteTestada { req, result });
        });
    }

    /// Começa o download com os arquivos escolhidos.
    pub fn add(&self, r: Resolved, folder: PathBuf, paused: bool) {
        let remote = self.remote();
        self.rt.spawn(async move {
            if let Err(e) = remote.add(r, folder, paused, true).await {
                remote.send(EngineEvent::Error(e));
            }
        });
    }

    /// Acesso ao motor que pode ir para outras tarefas do runtime.
    pub fn remote(&self) -> Remote {
        Remote {
            session: self.session.clone(),
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
            rede: self.rede.clone(),
            limits: self.limits.clone(),
            ip: self.ip.clone(),
            exigida: self.vpn_tx.subscribe(),
        }
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        self.rt.handle()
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
        self.remote().apply_limits(down_kbps, up_kbps);
    }

    pub fn snapshot(&self) -> (Vec<Row>, Totals) {
        self.remote().snapshot()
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

/// Mantém a sessão do librqbit de acordo com a rede: inicia, para quando a VPN cai e
/// reinicia quando ela volta (ou volta com outro endereço).
struct Supervisor {
    session: Arc<RwLock<Option<Arc<Session>>>>,
    port_slot: Arc<RwLock<Option<u16>>>,
    rede: Arc<RwLock<EstadoRede>>,
    ip: Arc<RwLock<IpVisivel>>,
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
        // Com um lugar só: conferir a VPN nova encerra a conferência da anterior.
        let mut vigia = JoinSet::new();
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
                vigia.shutdown().await;
                *self.ip.write().unwrap() = IpVisivel::Conferindo;
                self.parar().await;
                if let EstadoRede::Vpn(a) = &desejada {
                    let (ip, ctx) = (self.ip.clone(), self.ctx.clone());
                    vigia.spawn(rede::vigiar_ip(a.clone(), move |novo| {
                        *ip.write().unwrap() = novo;
                        ctx.request_repaint();
                    }));
                }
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
        let vpn = match rede {
            EstadoRede::Vpn(a) => Some((a.nome.as_str(), rede::Dns::novo(a)?)),
            _ => None,
        };
        let limits = *self.limits.read().unwrap();
        // Tenta a porta escolhida; se estiver ocupada, deixa o sistema escolher uma.
        let nova = |port| {
            #[allow(unused_mut)]
            let mut opts = session_options(port, limits, vpn.clone());
            // O firewall do Windows pergunta uma vez por executável, e cada versão dos testes é
            // um executável novo: no PC de alguém, eles não abrem portas para a rede. No CI, sim.
            #[cfg(all(test, windows))]
            if std::env::var_os("CI").is_none() {
                opts.listen = None;
                opts.dht = None;
                opts.disable_local_service_discovery = true;
            }
            Session::new_with_opts(self.downloads.clone(), opts)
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

// ---------------------------------------------------------------- remote

/// Resultado de buscar as informações de um torrent.
pub enum Resolution {
    New(Box<Resolved>),
    Already { name: String, info_hash: String },
}

/// Parte do motor que não depende da janela: a mesma sessão, usada tanto pela interface
/// quanto pelo controle por assistentes (`controle.rs`).
#[derive(Clone)]
pub struct Remote {
    session: Arc<RwLock<Option<Arc<Session>>>>,
    tx: mpsc::Sender<EngineEvent>,
    ctx: egui::Context,
    rede: Arc<RwLock<EstadoRede>>,
    limits: Arc<RwLock<LimitsConfig>>,
    ip: Arc<RwLock<IpVisivel>>,
    exigida: watch::Receiver<Option<String>>,
}

impl Remote {
    #[cfg(test)]
    pub fn sem_sessao(rede: EstadoRede) -> Self {
        let exigida = match &rede {
            EstadoRede::SemVpn(nome) => Some(nome.clone()),
            _ => None,
        };
        Remote {
            session: Default::default(),
            tx: mpsc::channel().0,
            ctx: Default::default(),
            rede: Arc::new(RwLock::new(rede)),
            limits: Arc::new(RwLock::new(limits_config(0, 0))),
            ip: Arc::new(RwLock::new(IpVisivel::Conferindo)),
            exigida: watch::channel(exigida).1,
        }
    }

    pub fn send(&self, ev: EngineEvent) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint();
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.read().unwrap().clone()
    }

    pub fn rede(&self) -> EstadoRede {
        self.rede.read().unwrap().clone()
    }

    /// Por onde sai uma conexão que não é de torrent. Parte da escolha da pessoa, e não de
    /// `rede()`, que demora um instante para acompanhar uma troca.
    pub fn saida(&self) -> Saida {
        Saida::atual(self.exigida.borrow().as_deref())
    }

    pub fn ip_visivel(&self) -> IpVisivel {
        *self.ip.read().unwrap()
    }

    /// A sessão pode ainda estar subindo: espera um pouco. Sem a VPN exigida, nem tenta.
    pub async fn wait_session(&self) -> Result<Arc<Session>, String> {
        for _ in 0..100 {
            if matches!(self.rede(), EstadoRede::SemVpn(_)) {
                return Err(SEM_VPN.into());
            }
            if let Some(s) = self.session() {
                return Ok(s);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err("O motor de torrent não iniciou.".into())
    }

    /// Busca as informações do torrent (lista de arquivos) sem começar o download.
    pub async fn resolve(&self, source: Source, timeout: Duration) -> Result<Resolution, String> {
        let session = self.wait_session().await?;
        let source = match source {
            Source::DaFonte { url, titulo } => busca::abrir(&url, &titulo, &self.saida()).await?,
            outra => outra,
        };

        let mut trackers = Vec::new();
        let add = match &source {
            Source::Magnet(m) => {
                if let Ok(mg) = Magnet::parse(m) {
                    trackers = mg.trackers.clone();
                }
                AddTorrent::from_url(m.clone())
            }
            Source::Url(u) | Source::DaFonte { url: u, .. } => AddTorrent::from_url(u.clone()),
            Source::Bytes { bytes, .. } => AddTorrent::from_bytes(bytes.clone()),
            Source::File(p) => match tokio::fs::read(p).await {
                Ok(b) => AddTorrent::from_bytes(b),
                Err(e) => return Err(format!("Não consegui ler o arquivo: {e}")),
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
                return Err("A conexão mudou durante a busca. Tente de novo.".into());
            }
            r = tokio::time::timeout(timeout, session.add_torrent(add, Some(opts))) => r,
        };
        let r = match res {
            Err(_) => {
                return Err("Ninguém respondeu com as informações desse torrent. \
                            Pode não haver ninguém compartilhando agora."
                    .into());
            }
            Ok(Err(e)) => return Err(friendly_error(&e)),
            Ok(Ok(AddTorrentResponse::AlreadyManaged(_, h)))
            | Ok(Ok(AddTorrentResponse::Added(_, h))) => {
                return Ok(Resolution::Already {
                    name: h.name().unwrap_or_else(|| "Esse torrent".into()),
                    info_hash: h.info_hash().as_string(),
                });
            }
            Ok(Ok(AddTorrentResponse::ListOnly(r))) => r,
        };
        // Com `list_only`, o librqbit não avisa que o torrent já está na lista.
        if let Some(h) = session.get(TorrentIdOrHash::Hash(r.info_hash)) {
            return Ok(Resolution::Already {
                name: h.name().unwrap_or_else(|| "Esse torrent".into()),
                info_hash: h.info_hash().as_string(),
            });
        }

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
        let has_dir = r.info.iter_file_details().count() > 1 || r.info.info().files.is_some();
        let subfolder = if has_dir {
            r.output_folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        } else {
            None
        };
        Ok(Resolution::New(Box::new(Resolved {
            name,
            files,
            subfolder,
            torrent_bytes: r.torrent_bytes.to_vec(),
            peers: r.seen_peers,
            trackers,
        })))
    }

    /// Começa o download com os arquivos escolhidos. Devolve o info-hash.
    /// `overwrite` aceita arquivos que já existem na pasta: confere e completa o que faltar.
    pub async fn add(
        &self,
        r: Resolved,
        folder: PathBuf,
        paused: bool,
        overwrite: bool,
    ) -> Result<String, String> {
        let session = self.wait_session().await?;
        let selected: Vec<usize> = r.files.iter().filter(|f| f.selected).map(|f| f.index).collect();
        let all = selected.len() == r.files.len();
        let output = r.output_folder(&folder);
        let opts = AddTorrentOptions {
            paused,
            only_files: if all { None } else { Some(selected) },
            output_folder: Some(output.to_string_lossy().into_owned()),
            overwrite,
            initial_peers: (!r.peers.is_empty()).then_some(r.peers),
            trackers: (!r.trackers.is_empty()).then_some(r.trackers),
            ..Default::default()
        };
        let res = session
            .add_torrent(AddTorrent::from_bytes(r.torrent_bytes), Some(opts))
            .await
            .map_err(|e| format!("Não deu para adicionar “{}”: {}", r.name, friendly_error(&e)))?;
        let hash = match &res {
            AddTorrentResponse::AlreadyManaged(_, h) | AddTorrentResponse::Added(_, h) => {
                h.info_hash().as_string()
            }
            AddTorrentResponse::ListOnly(r) => r.info_hash.as_string(),
        };
        self.send(EngineEvent::Added { name: r.name });
        Ok(hash)
    }

    /// Pausa, retoma ou tira da lista (sem apagar os arquivos).
    pub async fn act(&self, id: usize, action: Action) -> Result<(), String> {
        let session = self.wait_session().await?;
        let handle = session
            .get(TorrentIdOrHash::Id(id))
            .ok_or("Esse torrent não está mais na lista.")?;
        let res = match action {
            Action::Pause => session.pause(&handle).await,
            Action::Resume => session.unpause(&handle).await,
            Action::Remove => session.delete(TorrentIdOrHash::Id(id), false).await,
        };
        self.ctx.request_repaint();
        res.map_err(|e| friendly_error(&e))
    }

    pub fn apply_limits(&self, down_kbps: u32, up_kbps: u32) {
        let cfg = limits_config(down_kbps, up_kbps);
        // Guardado também para a próxima sessão, se o motor reiniciar por causa da VPN.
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Pause,
    Resume,
    Remove,
}

mod futures_like {
    pub type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>;
}

/// Com `adaptador`, tudo que é torrent (pares, DHT e trackers) sai só por ele, em IPv4.
/// UPnP e a busca de pares na rede local ficam desligados, porque são da rede de fora da VPN.
///
/// Nada que se repita entre as duas redes, para ninguém ligar o IP da VPN ao real: na DHT, o
/// identificador e a porta são sorteados a cada conexão, em vez de virem do arquivo usado sem VPN.
/// A porta dos pares também, a menos que a pessoa tenha escolhido uma (a VPN pode ter
/// redirecionamento para ela).
fn session_options(port: u16, limits: LimitsConfig, vpn: Option<(&str, rede::Dns)>) -> SessionOptions {
    let (adaptador, dns) = vpn.unzip();
    let port = if adaptador.is_some() && port == PORTA_PADRAO { 0 } else { port };
    let dht = match adaptador {
        Some(_) => DhtSessionConfig { persistence: None, ..Default::default() },
        None => DhtSessionConfig::default(),
    };
    SessionOptions {
        dht: Some(dht),
        bind_device_resolver: dns.map(|d| Arc::new(d) as Arc<dyn HostResolver>),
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
        // O nome fica o do librqbit, igual ao de outros programas que o usam: "Mare" é raro e
        // ajudaria a reconhecer a pessoa.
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
        do_site: h.with_metadata(|m| !m.webseeds.is_empty()).unwrap_or(false),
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
    } else if low.contains("unsafe name in torrent") {
        "Esse torrent tem um nome de arquivo que não é seguro no Windows. O Maré não o abre.".into()
    } else if low.contains("malformed torrent") {
        "Esse torrent está malformado. O Maré não o abre.".into()
    } else if low.contains("too many files in torrent") {
        "Esse torrent tem arquivos demais (o limite é de 200 mil). O Maré não o abre.".into()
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

    fn sha1(dados: &[u8]) -> Vec<u8> {
        use sha1::{Digest, Sha1};
        Sha1::digest(dados).to_vec()
    }

    /// Um site com os arquivos do torrent, que aceita pedir só um trecho. Anota os pedidos.
    async fn site(arquivos: HashMap<&'static str, Vec<u8>>, pedidos: Arc<std::sync::Mutex<Vec<String>>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}/download/", l.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let (arquivos, pedidos) = (arquivos.clone(), pedidos.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0; 8192];
                    let n = s.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let caminho = req.split(' ').nth(1).unwrap().to_string();
                    pedidos.lock().unwrap().push(caminho.clone());
                    let faixa = req.split("range: bytes=").nth(1).unwrap().lines().next().unwrap();
                    let (de, ate) = faixa.trim().split_once('-').unwrap();
                    let (status, corpo) = match arquivos.get(caminho.as_str()) {
                        Some(a) => ("206 Partial Content", a[de.parse().unwrap()..=ate.parse().unwrap()].to_vec()),
                        None => ("404 Not Found", Vec::new()),
                    };
                    let topo = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", corpo.len());
                    let _ = s.write_all(&[topo.into_bytes(), corpo].concat()).await;
                });
            }
        });
        base
    }

    /// Como no Internet Archive: ninguém semeando, e o próprio site tem os arquivos.
    #[tokio::test(flavor = "multi_thread")]
    async fn baixa_direto_do_site() {
        const PARTE: usize = 32768;
        let a: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..70_000u32).map(|i| (i % 241) as u8).collect();
        let tudo = [a.clone(), b.clone()].concat();
        let mut trocado = b.clone();
        *trocado.last_mut().unwrap() ^= 1;

        let pedidos = Arc::new(std::sync::Mutex::new(Vec::new()));
        let certo = HashMap::from([("/download/item/a%20b.bin", a.clone()), ("/download/item/sub/b.bin", b.clone())]);
        // Outro site em que o segundo arquivo mudou depois que o torrent foi feito.
        let mudou = HashMap::from([("/download/item/a%20b.bin", a.clone()), ("/download/item/sub/b.bin", trocado)]);
        let certo = site(certo, pedidos.clone()).await;
        let mudou = site(mudou, pedidos.clone()).await;

        let torrent = |url: &str| {
            let hashes: Vec<u8> = tudo.chunks(PARTE).flat_map(sha1).collect();
            let mut t = b"d4:infod5:filesld6:lengthi100000e4:pathl7:a b.bineed6:lengthi70000e4:pathl3:sub5:b.bineee4:name4:item12:piece lengthi32768e6:pieces".to_vec();
            t.extend(format!("{}:", hashes.len()).bytes());
            t.extend(hashes);
            t.extend(format!("e8:url-listl{}:{url}ee", url.len()).bytes());
            t
        };
        let dir = std::env::temp_dir().join(format!("mare-site-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sessao = Session::new_with_opts(
            dir.clone(),
            SessionOptions { dht: None, listen: None, disable_local_service_discovery: true, ..Default::default() },
        )
        .await
        .unwrap();
        let adicionar = async |url: &str, pasta: &str| {
            let opts = AddTorrentOptions {
                output_folder: Some(dir.join(pasta).to_string_lossy().into_owned()),
                ..Default::default()
            };
            sessao.add_torrent(AddTorrent::from_bytes(torrent(url)), Some(opts)).await.unwrap().into_handle().unwrap()
        };

        let h = adicionar(&certo, "certo").await;
        tokio::time::timeout(Duration::from_secs(20), h.wait_until_completed()).await.expect("não baixou").unwrap();
        assert_eq!(std::fs::read(dir.join("certo/a b.bin")).unwrap(), a);
        assert_eq!(std::fs::read(dir.join("certo/sub/b.bin")).unwrap(), b);
        assert!(make_row(0, &h).do_site);
        // O Windows precisa saber que o arquivo veio da internet.
        #[cfg(windows)]
        assert!(std::fs::read_to_string(dir.join("certo/a b.bin:Zone.Identifier")).unwrap().contains("ZoneId=3"));
        sessao.delete(TorrentIdOrHash::Hash(h.info_hash()), false).await.unwrap();

        // O que não confere não é gravado nem pedido para sempre; o resto baixa.
        pedidos.lock().unwrap().clear();
        let h = adicionar(&mudou, "mudou").await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        let st = h.stats();
        assert!(!st.finished);
        assert_eq!(st.progress_bytes, (5 * PARTE) as u64);
        let antes = pedidos.lock().unwrap().len();
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(pedidos.lock().unwrap().len(), antes);

        sessao.stop().await;

        // Preso ao adaptador da VPN, o pedido não sai por fora dele: o site local, que só a
        // interface de loopback alcança, não pode receber nada.
        #[cfg(target_os = "linux")]
        if let Some(a) = vpn::listar().into_iter().next() {
            let opts = SessionOptions {
                dht: None,
                listen: None,
                disable_local_service_discovery: true,
                bind_device_name: Some(a.nome),
                ipv4_only: true,
                ..Default::default()
            };
            let sessao = Session::new_with_opts(dir.clone(), opts).await.unwrap();
            pedidos.lock().unwrap().clear();
            let opts = AddTorrentOptions {
                output_folder: Some(dir.join("vpn").to_string_lossy().into_owned()),
                ..Default::default()
            };
            sessao.add_torrent(AddTorrent::from_bytes(torrent(&certo)), Some(opts)).await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert!(pedidos.lock().unwrap().is_empty());
            sessao.stop().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn torrent_com(pasta: &str, arquivo: &str, site: &str) -> Vec<u8> {
        let mut t = format!(
            "d4:infod5:filesld6:lengthi5e4:pathl4:leiaeed6:lengthi5e4:pathl{}:{arquivo}eee4:name{}:{pasta}12:piece lengthi16384e6:pieces20:",
            arquivo.len(),
            pasta.len()
        )
        .into_bytes();
        t.extend([7u8; 20]);
        t.extend(format!("e8:url-list{}:{site}e", site.len()).bytes());
        t
    }

    async fn sessao_isolada(nome: &str) -> (Arc<Session>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mare-{nome}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let opts = SessionOptions { dht: None, listen: None, disable_local_service_discovery: true, ..Default::default() };
        (Session::new_with_opts(dir.clone(), opts).await.unwrap(), dir)
    }

    /// No Windows, "C:x" e "a:b" não são nomes: apontam para outro lugar.
    #[tokio::test(flavor = "multi_thread")]
    async fn recusa_nome_que_sai_da_pasta() {
        let (sessao, dir) = sessao_isolada("nomes").await;
        let abrir = async |pasta: &str, arquivo: &str| {
            let opts = AddTorrentOptions { list_only: true, ..Default::default() };
            sessao.add_torrent(AddTorrent::from_bytes(torrent_com(pasta, arquivo, "")), Some(opts)).await
        };
        for ruim in ["foto\u{202e}gpj.exe", "foto\u{2067}gpj.exe", "C:prova.dll", "C:", "a:b", ".. ", "..", "a/b", "a\\b"] {
            assert!(abrir("pacote", ruim).await.is_err(), "{ruim}");
        }
        let e = abrir("C:pacote", "ok").await.err().unwrap();
        assert!(friendly_error(&e).contains("não é seguro"), "{e:#}");
        for bom in ["a.b", "...e fim.mkv", ".oculto", "صورة.jpg", "Ação (2026) [x]"] {
            assert!(abrir("pacote", bom).await.is_ok(), "{bom}");
        }
        sessao.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nem por redirecionamento, nem por um nome que leva a este computador.
    #[tokio::test(flavor = "multi_thread")]
    async fn site_do_torrent_nao_alcanca_a_rede_local() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let porta = l.local_addr().unwrap().port();
        let pedidos: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let anotar = pedidos.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                anotar.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().into());
                let r = "HTTP/1.1 302 Found\r\nLocation: /alvo?acao=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(r.as_bytes()).await;
            }
        });
        let (sessao, dir) = sessao_isolada("rede-local").await;
        for (host, chega) in [("127.0.0.1", true), ("localhost", false)] {
            let t = torrent_com(host, "b", &format!("http://{host}:{porta}/"));
            sessao.add_torrent(AddTorrent::from_bytes(t), None).await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            let p = pedidos.lock().unwrap().clone();
            // O caminho leva o nome do torrent, que aqui é o do servidor.
            assert_eq!(p.iter().any(|p| p.contains(&format!("/{host}/"))), chega, "{host}: {p:?}");
            assert!(!p.iter().any(|p| p.contains("alvo")), "{p:?}");
        }
        sessao.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// O tracker também é escolhido pelo autor do torrent: nem direto, nem por redirecionamento,
    /// nem por um nome que leva a este computador. Um tracker local comum segue valendo.
    #[tokio::test(flavor = "multi_thread")]
    async fn tracker_nao_alcanca_a_rede_local() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let porta = l.local_addr().unwrap().port();
        let pedidos: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let anotar = pedidos.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let linha = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_string();
                anotar.lock().unwrap().push(linha.split(['?', ' ']).nth(1).unwrap_or_default().into());
                let r = "HTTP/1.1 302 Found\r\nLocation: /alvo?acao=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(r.as_bytes()).await;
            }
        });
        let (sessao, dir) = sessao_isolada("tracker-local").await;
        let trackers = ["127.0.0.1:P/cgi", "127.0.0.1:P/announce?acao=1", "localhost:P/announce", "127.0.0.1:P/announce"];
        let trackers = trackers.iter().map(|t| format!("http://{}", t.replace('P', &porta.to_string()))).collect();
        let opts = AddTorrentOptions { trackers: Some(trackers), ..Default::default() };
        sessao.add_torrent(AddTorrent::from_bytes(torrent_com("t", "b", "")), Some(opts)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*pedidos.lock().unwrap(), ["/announce"]);
        sessao.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recusa_torrent_malformado() {
        let (sessao, dir) = sessao_isolada("malformado").await;
        let abrir = async |arquivos: &str, parte: &str| {
            let mut t = format!("d4:infod{arquivos}4:name1:t12:piece lengthi{parte}e6:pieces20:").into_bytes();
            t.extend([7u8; 20]);
            t.extend(b"ee");
            let opts = AddTorrentOptions { list_only: true, ..Default::default() };
            sessao.add_torrent(AddTorrent::from_bytes(t), Some(opts)).await.err().map(|e| friendly_error(&e))
        };
        assert_eq!(abrir("6:lengthi5e", "16384").await, None);
        let max = u64::MAX;
        let soma = format!("5:filesld6:lengthi{max}e4:pathl1:aeed6:lengthi10e4:pathl1:beee");
        for (arquivos, parte) in [("6:lengthi5e", "0"), ("6:lengthi99999e", "16384"), (&format!("6:lengthi{max}e"), "16384"), (&soma, "16384")] {
            assert!(abrir(arquivos, parte).await.unwrap().contains("malformado"), "{arquivos} {parte}");
        }
        let muitos: String = (0..200_001).map(|i| format!("d6:lengthi0e4:pathl6:{i:06}ee")).collect();
        assert!(abrir(&format!("5:filesl{muitos}e"), "16384").await.unwrap().contains("demais"));
        sessao.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn com_vpn_nada_sai_por_fora() {
        let a = Adaptador { nome: "wg0".into(), indice: 1, ip: [10, 0, 0, 2].into() };
        let vpn = || Some(("wg0", rede::Dns::novo(&a).unwrap()));
        let o = session_options(PORTA_PADRAO, LimitsConfig::default(), vpn());
        let l = o.listen.unwrap();
        assert_eq!(o.bind_device_name.as_deref(), Some("wg0"));
        assert!(o.ipv4_only && l.ipv4_only);
        assert!(o.disable_local_service_discovery);
        assert!(!l.enable_upnp_port_forwarding);
        // Nem o DNS do sistema, nem o que identificaria a pessoa fora da VPN.
        assert!(o.bind_device_resolver.is_some());
        assert!(o.dht.unwrap().persistence.is_none());
        assert_eq!(l.listen_addr.port(), 0);
        let escolhida = session_options(50000, LimitsConfig::default(), vpn());
        assert_eq!(escolhida.listen.unwrap().listen_addr.port(), 50000);

        let o = session_options(6891, LimitsConfig::default(), None);
        assert!(o.bind_device_name.is_none() && !o.ipv4_only);
        assert!(o.listen.unwrap().enable_upnp_port_forwarding);
    }

    /// Usa a internet de verdade: `cargo test -- --ignored`. Preso a um adaptador e sem nada
    /// guardado, só entra na DHT quem resolveu os endereços iniciais pelo DNS da VPN.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de internet"]
    async fn entra_na_dht_pelo_adaptador() {
        let a = vpn::listar().into_iter().next().unwrap();
        let dns = rede::Dns::novo(&a).unwrap();
        let dir = std::env::temp_dir().join(format!("mare-dht-{}", std::process::id()));
        let opts = SessionOptions {
            persistence: None,
            ..session_options(0, LimitsConfig::default(), Some((&a.nome, dns)))
        };
        let sessao = Session::new_with_opts(dir.clone(), opts).await.unwrap();
        let mut nos = 0;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            nos = sessao.get_dht().unwrap().stats().routing_table_size;
            if nos > 0 {
                break;
            }
        }
        sessao.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(nos > 0);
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
