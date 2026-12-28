//! A janela do Maré.

mod tela_busca;

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Frame, Id, Layout, Margin, RichText, ScrollArea,
    Sense, Stroke, TextEdit, Ui, vec2,
};

use raw_window_handle::HasWindowHandle;

use crate::{
    atualizacao::{Atualizador, Estado as Atualizacao},
    bandeja::{Bandeja, Comando},
    controle::Controle,
    engine::{Engine, EngineEvent, EstadoRede, Resolved, Row, Source, Status, Totals, magnet_hash},
    instalacao,
    instancia::{Aviso, Instancia},
    rede::IpVisivel,
    settings::{Settings, Tema},
    theme::{self, Palette, semibold},
    util,
    vpn::{self, Adaptador},
    widgets,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Downloading,
    Seeding,
    Done,
    Paused,
    Errors,
}

impl Filter {
    fn matches(self, s: Status) -> bool {
        match self {
            Filter::All => true,
            Filter::Downloading => matches!(s, Status::Downloading | Status::Checking),
            Filter::Seeding => s == Status::Seeding,
            Filter::Done => matches!(s, Status::Done | Status::Seeding),
            Filter::Paused => s == Status::Paused,
            Filter::Errors => s == Status::Error,
        }
    }
}

enum AddStage {
    Input { text: String, error: Option<String>, focus: bool },
    Resolving { req: u64, label: String, source: Source },
    Files(Box<Resolved>),
    Failed { message: String, source: Option<Source> },
    Already(String),
}

struct AddDialog {
    stage: AddStage,
    folder: PathBuf,
    paused: bool,
    error: Option<String>,
}

struct DeleteDialog {
    id: usize,
    name: String,
    delete_files: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Success,
    Error,
}

struct Toast {
    text: String,
    kind: ToastKind,
    until: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tela {
    Downloads,
    Busca,
}

pub struct MareApp {
    engine: Engine,
    controle: Controle,
    settings: Settings,
    pal: Palette,
    applied_dark: Option<bool>,

    rows: Vec<Row>,
    totals: Totals,
    last_snapshot: Instant,
    /// Torrents que já existiam quando a sessão ficou pronta.
    startup_ids: Option<HashSet<usize>>,
    /// Torrents vistos pelo menos uma vez.
    seen: HashSet<usize>,
    /// Torrents incompletos que merecem aviso quando terminarem.
    watching: HashSet<usize>,

    tela: Tela,
    busca: tela_busca::Busca,
    filter: Filter,
    search: String,

    add: Option<AddDialog>,
    queue: VecDeque<Source>,
    delete: Option<DeleteDialog>,
    show_settings: bool,
    /// Rola as configurações, ao abrir, até a parte da VPN.
    mostrar_vpn: bool,
    toasts: Vec<Toast>,
    next_req: u64,

    start_error: Option<String>,
    clipboard_checked: Option<String>,
    clipboard_offer: Option<(String, String)>,
    was_focused: bool,
    save_at: Option<Instant>,
    /// Adaptadores mostrados nas configurações, relidos de tempos em tempos.
    adaptadores: (Instant, Vec<Adaptador>),

    /// Segura a trava de "um Maré por vez" enquanto o app viver.
    _instancia: Option<Instancia>,
    avisos: Option<mpsc::Receiver<Aviso>>,
    bandeja: Option<Bandeja>,
    /// Quando tentar de novo criar o ícone: ao iniciar o Windows, a barra pode ainda não existir.
    bandeja_em: Instant,
    atualizador: Atualizador,
    instalado: bool,
    inicia_com_windows: bool,
    oculta: bool,
    /// O próximo fechamento da janela encerra o app de verdade.
    saindo: bool,
    /// A versão nova já está no lugar desta.
    trocada: bool,
}

impl MareApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        initial: Option<Source>,
        instancia: Option<Instancia>,
        escondido: bool,
    ) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        let settings = Settings::load();
        let engine = Engine::start(cc.egui_ctx.clone(), &settings);
        let avisos = instancia.as_ref().and_then(|i| i.atender(cc.egui_ctx.clone()).ok());
        let atualizador = Atualizador::iniciar(engine.runtime(), cc.egui_ctx.clone(), engine.remote(), settings.atualizar_sozinho);
        let escondido = escondido && initial.is_none();
        if escondido {
            disfarcar(cc, true);
        }
        let mut app = Self {
            engine,
            controle: Controle::default(),
            pal: Palette::dark(),
            applied_dark: None,
            settings,
            rows: Vec::new(),
            totals: Totals::default(),
            last_snapshot: Instant::now() - Duration::from_secs(5),
            startup_ids: None,
            seen: HashSet::new(),
            watching: HashSet::new(),
            tela: Tela::Downloads,
            busca: Default::default(),
            filter: Filter::All,
            search: String::new(),
            add: None,
            queue: VecDeque::new(),
            delete: None,
            show_settings: false,
            mostrar_vpn: false,
            toasts: Vec::new(),
            next_req: 1,
            start_error: None,
            clipboard_checked: None,
            clipboard_offer: None,
            was_focused: false,
            save_at: None,
            adaptadores: (Instant::now(), vpn::listar()),
            _instancia: instancia,
            avisos,
            bandeja: None,
            bandeja_em: Instant::now(),
            atualizador,
            instalado: instalacao::instalado(),
            inicia_com_windows: instalacao::inicia_com_windows(),
            oculta: escondido,
            saindo: false,
            trocada: false,
        };
        if let Some(src) = initial {
            app.queue.push_back(src);
        }
        app
    }

    // ------------------------------------------------------------ estado

    fn update_theme(&mut self, ctx: &egui::Context) {
        let dark = match self.settings.tema {
            Tema::Escuro => true,
            Tema::Claro => false,
            Tema::Sistema => ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark),
        };
        if self.applied_dark != Some(dark) {
            self.pal = if dark { Palette::dark() } else { Palette::light() };
            theme::apply(ctx, &self.pal);
            self.applied_dark = Some(dark);
        }
    }

    fn toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.toasts.push(Toast {
            text: text.into(),
            kind,
            until: Instant::now() + Duration::from_secs(if kind == ToastKind::Error { 7 } else { 4 }),
        });
    }

    fn save_soon(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(600));
    }

    fn handle_events(&mut self) {
        for ev in self.engine.poll_events() {
            match ev {
                EngineEvent::Ready => self.start_error = None,
                EngineEvent::StartFailed(e) => self.start_error = Some(e),
                EngineEvent::Resolved { req, result } => {
                    let Some(dlg) = self.add.as_mut() else { continue };
                    let AddStage::Resolving { req: cur, source, .. } = &dlg.stage else { continue };
                    if *cur != req {
                        continue;
                    }
                    let source = source.clone();
                    dlg.stage = match result {
                        Ok(r) => AddStage::Files(Box::new(r)),
                        Err(message) => AddStage::Failed { message, source: Some(source) },
                    };
                }
                EngineEvent::AlreadyAdded { req, name } => {
                    if let Some(dlg) = self.add.as_mut()
                        && matches!(&dlg.stage, AddStage::Resolving { req: cur, .. } if *cur == req)
                    {
                        dlg.stage = AddStage::Already(name);
                    }
                }
                EngineEvent::Added { name } => self.toast(ToastKind::Info, format!("Baixando “{name}”")),
                EngineEvent::LimitsChanged { down_kbps, up_kbps } => {
                    self.settings.limite_download_kbps = down_kbps;
                    self.settings.limite_upload_kbps = up_kbps;
                    self.save_soon();
                    self.toast(ToastKind::Info, "Limite de velocidade alterado pelo assistente");
                }
                EngineEvent::Encontrados { req, fonte, result } => self.busca.chegou(req, fonte, result),
                EngineEvent::FonteTestada { req, result } => self.fonte_testada(req, result),
                EngineEvent::FonteAdicionada(f) => {
                    self.toast(ToastKind::Info, format!("Fonte “{}” adicionada pelo assistente", f.nome));
                    if !self.settings.fontes.iter().any(|o| o.url == f.url) {
                        self.settings.fontes.push(f);
                    }
                    self.save_soon();
                }
                EngineEvent::FonteRemovida(f) => {
                    self.settings.fontes.retain(|o| o.url != f.url);
                    self.save_soon();
                    self.toast(ToastKind::Info, format!("Fonte “{}” removida pelo assistente", f.nome));
                }
                EngineEvent::Error(e) => self.toast(ToastKind::Error, e),
            }
        }
    }

    fn refresh(&mut self) {
        if self.last_snapshot.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.last_snapshot = Instant::now();
        if matches!(self.engine.rede(), EstadoRede::SemVpn(_)) {
            self.start_error = None;
        }
        let (rows, totals) = self.engine.snapshot();
        self.totals = totals;

        // Aviso de "concluído": só para torrents que vimos incompletos nesta sessão, ou que
        // foram adicionados agora. Ao abrir o app, os que já estavam prontos passam pela
        // verificação de arquivos e não podem gerar aviso de novo.
        if self.engine.is_ready() && self.startup_ids.is_none() {
            self.startup_ids = Some(rows.iter().map(|r| r.id).collect());
        }
        let mut finished_now = Vec::new();
        for r in &rows {
            let is_new = self.startup_ids.as_ref().is_some_and(|s| !s.contains(&r.id));
            let first_sight = self.seen.insert(r.id);
            if !r.finished && (r.status != Status::Checking || is_new) {
                self.watching.insert(r.id);
            }
            let tiny_new = is_new && first_sight;
            if r.finished && r.total_bytes > 0 && (self.watching.remove(&r.id) || tiny_new) {
                finished_now.push(r.clone());
            }
        }
        for r in finished_now {
            self.on_finished(&r);
        }

        // O magnet oferecido pela área de transferência já foi adicionado? Some a faixa.
        if let Some((text, _)) = &self.clipboard_offer
            && let Some(hash) = magnet_hash(text)
            && rows.iter().any(|r| r.info_hash.eq_ignore_ascii_case(&hash))
        {
            self.clipboard_offer = None;
        }
        self.rows = rows;
    }

    fn on_finished(&mut self, r: &Row) {
        self.toast(ToastKind::Success, format!("Concluído: {}", r.name));
        if self.settings.notificar {
            notificar("Download concluído", &r.name);
        }
        if !self.settings.semear_depois && r.status == Status::Seeding {
            self.engine.pause(r.id);
        }
    }

    // ------------------------------------------------------------ segundo plano

    fn mostrar(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.oculta = false;
        disfarcar(frame, false);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn sair(&mut self, ctx: &egui::Context) {
        self.saindo = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn segundo_plano(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if self.bandeja.is_none() && cfg!(windows) && Instant::now() >= self.bandeja_em {
            self.bandeja = Bandeja::criar(ctx).ok();
            self.bandeja_em = Instant::now() + Duration::from_secs(5);
        }
        for c in self.bandeja.as_ref().map(Bandeja::comandos).unwrap_or_default() {
            match c {
                Comando::Abrir => self.mostrar(ctx, frame),
                Comando::Sair => self.sair(ctx),
            }
        }
        let avisos: Vec<Aviso> = self.avisos.iter().flat_map(|rx| rx.try_iter()).collect();
        for a in avisos {
            match a {
                Aviso::Abrir(pedido) => {
                    self.mostrar(ctx, frame);
                    match pedido.map(|p| Source::parse(&p)) {
                        Some(Some(src)) => self.queue.push_back(src),
                        Some(None) => self.toast(ToastKind::Error, "Isso não é um link magnet nem um .torrent."),
                        None => {}
                    }
                }
                Aviso::Sair => self.sair(ctx),
            }
        }

        let fechar = ctx.input(|i| i.viewport().close_requested());
        if fechar && !self.saindo && self.settings.segundo_plano && self.bandeja.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            esconder(ctx);
            self.oculta = true;
            if !self.settings.avisou_segundo_plano {
                self.settings.avisou_segundo_plano = true;
                self.save_soon();
                notificar("O Maré continua rodando", "Para abrir ou sair, use o ícone perto do relógio.");
            }
        }

        // Com a janela fechada ninguém está usando: é a hora de trocar de versão.
        if self.oculta && !self.saindo && self.add.is_none() && matches!(self.atualizador.estado(), Atualizacao::Pronta(_)) {
            self.atualizar(ctx);
        }
    }

    /// Troca para a versão já baixada e reabre do mesmo jeito (com ou sem janela).
    fn atualizar(&mut self, ctx: &egui::Context) {
        match instalacao::aplicar_nova().and_then(|_| instalacao::abrir_instalado(self.oculta)) {
            Ok(()) => {
                self.trocada = true;
                self.sair(ctx);
            }
            Err(e) => self.atualizador.falhou(format!("{e:#}")),
        }
    }

    fn instalar(&mut self, ctx: &egui::Context) {
        match instalacao::instalar().and_then(|_| instalacao::abrir_instalado(false)) {
            Ok(()) => self.sair(ctx),
            Err(e) => self.toast(ToastKind::Error, format!("Não deu para instalar: {e:#}")),
        }
    }

    fn opcoes_do_programa(&mut self, ui: &mut Ui) -> bool {
        let p = self.pal;
        let ctx = ui.ctx().clone();
        let nota = |t: String| RichText::new(t).size(12.0).color(p.muted);
        let mut changed = false;
        widgets::section(ui, &p, "PROGRAMA");
        changed |= ui.checkbox(&mut self.settings.segundo_plano, "Continuar rodando ao fechar a janela").changed();
        ui.label(nota("O Maré fica no ícone perto do relógio. Para encerrar, clique nele com o botão direito e em Sair.".into()));
        if !self.instalado {
            if widgets::secondary(ui, "Instalar neste computador").clicked() {
                self.instalar(&ctx);
            }
            ui.label(nota("Põe o Maré no menu Iniciar, abre junto com o Windows e passa a se atualizar sozinho. Não pede administrador e mantém tudo que está aqui.".into()));
            return changed;
        }
        let mut inicio = self.inicia_com_windows;
        if ui.checkbox(&mut inicio, "Abrir junto com o Windows, sem mostrar a janela").changed() {
            match instalacao::definir_inicio(inicio) {
                Ok(()) => self.inicia_com_windows = inicio,
                Err(e) => self.toast(ToastKind::Error, format!("Não deu para mudar: {e:#}")),
            }
        }
        if ui.checkbox(&mut self.settings.atualizar_sozinho, "Atualizar sozinho").changed() {
            self.atualizador.definir_automatico(self.settings.atualizar_sozinho);
            changed = true;
        }
        let estado = self.atualizador.estado();
        ui.horizontal_wrapped(|ui| {
            let ocupado = matches!(estado, Atualizacao::Procurando | Atualizacao::Baixando(_));
            if let Atualizacao::Pronta(_) = estado {
                if widgets::secondary(ui, "Atualizar agora").clicked() {
                    self.atualizar(&ctx);
                }
            } else if ui.add_enabled_ui(!ocupado, |ui| widgets::secondary(ui, "Procurar atualização").clicked()).inner {
                self.atualizador.procurar_agora();
            }
            ui.label(nota(match estado {
                Atualizacao::Parado => format!("Versão {}", env!("CARGO_PKG_VERSION")),
                Atualizacao::Procurando => "Procurando…".into(),
                Atualizacao::Baixando(v) => format!("Baixando a versão {v}…"),
                Atualizacao::EmDia => format!("Versão {}, a mais nova", env!("CARGO_PKG_VERSION")),
                Atualizacao::Pronta(v) => format!("A versão {v} está pronta"),
                Atualizacao::Falhou(e) => format!("Versão {}. Não deu para atualizar: {e}", env!("CARGO_PKG_VERSION")),
            }));
        });
        changed
    }

    // ------------------------------------------------------------ entrada

    fn open_add(&mut self, source: Option<Source>) {
        let folder = self.settings.pasta_downloads.clone();
        let stage = match source {
            Some(src) => {
                let req = self.next_req;
                self.next_req += 1;
                self.engine.resolve(req, src.clone());
                AddStage::Resolving { req, label: src.label(), source: src }
            }
            None => AddStage::Input { text: String::new(), error: None, focus: true },
        };
        self.add = Some(AddDialog { stage, folder, paused: false, error: None });
    }

    fn enqueue(&mut self, src: Source) {
        if self.add.is_none() {
            self.open_add(Some(src));
        } else {
            self.queue.push_back(src);
        }
    }

    fn close_add(&mut self) {
        if let Some(AddDialog { stage: AddStage::Resolving { req, .. }, .. }) = &self.add {
            self.engine.cancel_resolve(*req);
        }
        self.add = None;
        if let Some(next) = self.queue.pop_front() {
            self.open_add(Some(next));
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        // Arquivos arrastados para a janela.
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        let mut ignored = 0;
        for f in dropped {
            let path = f.path().to_path_buf();
            match Source::parse(&path.to_string_lossy()) {
                Some(src) => self.enqueue(src),
                None => ignored += 1,
            }
        }
        if ignored > 0 {
            self.toast(ToastKind::Error, "Só dá para soltar arquivos .torrent.");
        }

        // Ctrl+V fora de um campo de texto.
        let nothing_focused = ctx.memory(|m| m.focused().is_none());
        if nothing_focused && self.add.is_none() {
            let pasted: Vec<String> = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Paste(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect()
            });
            for t in pasted {
                match Source::parse(&t) {
                    Some(src) => self.enqueue(src),
                    None => self.toast(ToastKind::Error, "O texto colado não é um link magnet nem um .torrent."),
                }
            }
        }

        // Link magnet copiado: oferece para adicionar quando a janela ganha foco.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused && self.engine.is_ready() {
            self.check_clipboard();
        }
        self.was_focused = focused && self.engine.is_ready();
    }

    fn check_clipboard(&mut self) {
        let Ok(mut cb) = arboard::Clipboard::new() else { return };
        let Ok(text) = cb.get_text() else { return };
        let text = text.trim().to_string();
        if self.clipboard_checked.as_deref() == Some(text.as_str()) {
            return;
        }
        self.clipboard_checked = Some(text.clone());
        if !text.to_ascii_lowercase().starts_with("magnet:?") {
            return;
        }
        let Some(hash) = magnet_hash(&text) else { return };
        if self.rows.iter().any(|r| r.info_hash.eq_ignore_ascii_case(&hash)) {
            return;
        }
        let label = Source::Magnet(text.clone()).label();
        self.clipboard_offer = Some((text, label));
    }

    // ------------------------------------------------------------ desenho

    fn top_bar(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let resp = egui::Panel::top("topo")
            .frame(Frame::new().fill(p.panel).inner_margin(Margin::symmetric(16, 10)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    widgets::logo(ui, &p);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon(ui, &p, "⚙", "Configurações").clicked() {
                            self.show_settings = true;
                        }
                        if widgets::primary(ui, &p, "+  Adicionar").clicked() {
                            self.open_add(None);
                        }
                        ui.add_space(4.0);
                        let filtro = ui.add(
                            TextEdit::singleline(&mut self.search)
                                .hint_text("🔍  Filtrar meus downloads")
                                .desired_width(240.0)
                                .margin(Margin::symmetric(10, 7)),
                        );
                        if filtro.changed() {
                            self.tela = Tela::Downloads;
                        }
                    });
                });
            });
        let r = resp.response.rect;
        ui.painter().hline(r.x_range(), r.bottom(), Stroke::new(1.0, p.border));
    }

    fn side_bar(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let count = |f: Filter| self.rows.iter().filter(|r| f.matches(r.status)).count();
        let counts = [
            (Filter::All, "☰", "Todos", self.rows.len()),
            (Filter::Downloading, "⬇", "Baixando", count(Filter::Downloading)),
            (Filter::Seeding, "⬆", "Semeando", count(Filter::Seeding)),
            (Filter::Done, "✔", "Concluídos", count(Filter::Done)),
            (Filter::Paused, "⏸", "Pausados", count(Filter::Paused)),
        ];
        let errors = count(Filter::Errors);

        let resp = egui::Panel::left("lateral")
            .resizable(false)
            .exact_size(200.0)
            .frame(Frame::new().fill(p.panel).inner_margin(Margin::symmetric(10, 14)))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                if widgets::nav_item(ui, &p, "🔍", "Buscar torrents", 0, self.tela == Tela::Busca).clicked() {
                    self.abrir_busca();
                }
                ui.add_space(10.0);
                let na_lista = self.tela == Tela::Downloads;
                for (f, glyph, label, n) in counts {
                    if widgets::nav_item(ui, &p, glyph, label, n, na_lista && self.filter == f).clicked() {
                        self.filter = f;
                        self.tela = Tela::Downloads;
                    }
                }
                if errors > 0
                    && widgets::nav_item(ui, &p, "⚠", "Com erro", errors, na_lista && self.filter == Filter::Errors).clicked()
                {
                    self.filter = Filter::Errors;
                    self.tela = Tela::Downloads;
                }

                ui.add_space(18.0);
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    widgets::section(ui, &p, "LIMITE DE VELOCIDADE");
                });
                let mut changed = false;
                changed |= limit_slider(ui, &p, "⬇  Download", &mut self.settings.limite_download_kbps);
                changed |= limit_slider(ui, &p, "⬆  Upload", &mut self.settings.limite_upload_kbps);
                if changed {
                    self.engine
                        .set_limits(self.settings.limite_download_kbps, self.settings.limite_upload_kbps);
                    self.save_soon();
                }
            });
        let r = resp.response.rect;
        ui.painter().vline(r.right(), r.y_range(), Stroke::new(1.0, p.border));
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let t = self.totals;
        let resp = egui::Panel::bottom("status")
            .frame(Frame::new().fill(p.panel).inner_margin(Margin::symmetric(16, 7)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    let small = |s: String, c: Color32| RichText::new(s).size(12.5).color(c);
                    ui.label(small(format!("⬇ {}", util::speed(t.down_bps)), p.accent));
                    ui.label(small(format!("⬆ {}", util::speed(t.up_bps)), p.success));
                    let conectados = if t.peers == 1 { "par conectado" } else { "pares conectados" };
                    ui.label(small(format!("{} {conectados}", t.peers), p.muted));
                    if t.dht_nodes > 0 {
                        ui.label(small(format!("DHT {} nós", t.dht_nodes), p.muted));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let rede = self.engine.rede();
                        match &rede {
                            EstadoRede::Vpn(a) => {
                                let (texto, cor, explicacao) = situacao_da_vpn(&a.nome, self.engine.ip_visivel(), &p);
                                ui.label(small(texto, cor)).on_hover_text(explicacao);
                            }
                            EstadoRede::SemVpn(_) => {
                                ui.label(small("🔒 VPN desconectada".into(), p.danger));
                            }
                            EstadoRede::Livre => {
                                // Outra VPN pode estar cuidando do PC todo; o Maré só sabe que não a exige.
                                let aviso = egui::Label::new(small("⚠ Sem VPN".into(), p.warning)).sense(Sense::click());
                                let clicou = ui
                                    .add(aviso)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("O Maré não está exigindo VPN: quem baixa o mesmo torrent pode ver o seu IP. Clique para escolher a VPN.")
                                    .clicked();
                                if clicou {
                                    self.show_settings = true;
                                    self.mostrar_vpn = true;
                                }
                            }
                            EstadoRede::Iniciando => {}
                        }
                        if matches!(rede, EstadoRede::SemVpn(_)) {
                            // O aviso acima já explica; não há porta nem início em andamento.
                        } else if !self.engine.is_ready() && self.start_error.is_none() {
                            ui.label(small("Iniciando…".into(), p.muted));
                            ui.add(egui::Spinner::new().size(12.0));
                        } else if let Some(port) = self.engine.port {
                            ui.label(small(format!("Porta {port}"), p.faint));
                        }
                        let lim = self.settings.limite_download_kbps;
                        if lim > 0 {
                            ui.label(small(format!("Limite ⬇ {}", util::speed(lim as f64 * 1024.0)), p.warning));
                        }
                    });
                });
            });
        let r = resp.response.rect;
        ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, p.border));
    }

    fn central(&mut self, ui: &mut Ui) {
        let p = self.pal;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg).inner_margin(Margin::symmetric(20, 16)))
            .show(ui, |ui| {
                self.banners(ui);
                if self.tela == Tela::Busca {
                    self.tela_busca(ui);
                    return;
                }
                if self.rows.is_empty() && matches!(self.engine.rede(), EstadoRede::SemVpn(_)) {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Esperando a VPN").font(semibold(16.0)).color(p.muted));
                        ui.label(RichText::new("Seus downloads voltam para a lista quando ela conectar.").color(p.faint));
                    });
                    return;
                }
                if self.rows.is_empty() {
                    self.empty_state(ui);
                    return;
                }
                let q = self.search.trim().to_lowercase();
                let visible: Vec<Row> = self
                    .rows
                    .iter()
                    .filter(|r| self.filter.matches(r.status))
                    .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q))
                    .cloned()
                    .collect();
                if visible.is_empty() {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Nada por aqui").font(semibold(16.0)).color(p.muted));
                        ui.label(RichText::new("Nenhum download combina com esse filtro.").color(p.faint));
                    });
                    return;
                }
                ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    for r in &visible {
                        self.torrent_card(ui, r);
                    }
                    ui.add_space(8.0);
                });
            });
    }

    fn banners(&mut self, ui: &mut Ui) {
        let p = self.pal;
        if let Some(err) = &self.start_error {
            Frame::new()
                .fill(p.danger_soft)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("O motor de torrent não iniciou").font(semibold(14.0)).color(p.danger));
                    ui.label(RichText::new(err).size(12.5).color(p.danger));
                });
            ui.add_space(10.0);
        }
        if let EstadoRede::SemVpn(nome) = self.engine.rede() {
            Frame::new()
                .fill(p.danger_soft)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("Torrents parados: a VPN não está conectada").font(semibold(14.0)).color(p.danger));
                    ui.label(
                        RichText::new(format!(
                            "O Maré só usa a rede por “{nome}”. Conecte a VPN e tudo continua sozinho, ou troque isso nas configurações."
                        ))
                        .size(12.5)
                        .color(p.danger),
                    );
                });
            ui.add_space(10.0);
        }
        if let Atualizacao::Pronta(v) = self.atualizador.estado() {
            let mut agora = false;
            Frame::new()
                .fill(p.accent_soft)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("Maré {v} está pronto")).font(semibold(14.0)).color(p.text));
                        ui.label(RichText::new("Entra sozinho quando você fechar a janela.").color(p.muted));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            agora = widgets::primary(ui, &p, "Atualizar agora").clicked();
                        });
                    });
                });
            ui.add_space(10.0);
            if agora {
                self.atualizar(&ui.ctx().clone());
            }
        }
        let mut accept = None;
        let mut dismiss = false;
        if let Some((text, label)) = &self.clipboard_offer {
            Frame::new()
                .fill(p.accent_soft)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("🔗").color(p.accent));
                        ui.label(RichText::new("Link magnet copiado:").color(p.muted));
                        ui.add(egui::Label::new(RichText::new(label).font(semibold(14.0)).color(p.text)).truncate());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::secondary(ui, "Ignorar").clicked() {
                                dismiss = true;
                            }
                            if widgets::primary(ui, &p, "Adicionar").clicked() {
                                accept = Some(text.clone());
                            }
                        });
                    });
                });
            ui.add_space(10.0);
        }
        if let Some(t) = accept {
            self.clipboard_offer = None;
            self.enqueue(Source::Magnet(t));
        } else if dismiss {
            self.clipboard_offer = None;
        }
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let avail = ui.available_rect_before_wrap();
        let size = vec2(avail.width().min(520.0), 260.0);
        let rect = egui::Rect::from_center_size(avail.center() - vec2(0.0, 30.0), size);
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(18), p.panel);
        let border = egui::Shape::dashed_line(
            &rounded_points(rect.shrink(1.0), 18.0),
            Stroke::new(1.5, p.border),
            8.0,
            6.0,
        );
        painter.extend(border);
        let mark = egui::Rect::from_center_size(rect.center() - vec2(0.0, 62.0), vec2(56.0, 56.0));
        widgets::paint_mark(painter, mark, p.accent_soft, p.accent);
        painter.text(rect.center() + vec2(0.0, -8.0), Align2::CENTER_CENTER, "Arraste um arquivo .torrent para cá", semibold(17.0), p.text);
        painter.text(rect.center() + vec2(0.0, 18.0), Align2::CENTER_CENTER, "ou cole um link magnet com Ctrl+V", egui::FontId::proportional(14.0), p.muted);
        let btn = egui::Rect::from_center_size(rect.center() + vec2(0.0, 66.0), vec2(170.0, 34.0));
        let clicked = ui
            .scope_builder(egui::UiBuilder::new().max_rect(btn), |ui| {
                ui.centered_and_justified(|ui| widgets::primary(ui, &p, "+  Adicionar torrent").clicked()).inner
            })
            .inner;
        if clicked {
            self.open_add(None);
        }
    }

    fn torrent_card(&mut self, ui: &mut Ui, r: &Row) {
        let p = self.pal;
        let (strong, soft) = p.status(r.status);
        // O clique no cartão (duplo clique, menu do botão direito) é registrado antes do
        // conteúdo, para que os botões de dentro continuem recebendo os próprios cliques.
        let builder = egui::UiBuilder::new().id_salt(("card", r.id)).sense(Sense::click());
        let card = ui.scope_builder(builder, |ui| widgets::card_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 7.0;
            egui::Sides::new().truncate().show(
                ui,
                |ui| {
                    ui.label(RichText::new(icon_for(&r.name)).size(17.0).color(p.muted));
                    ui.add(egui::Label::new(RichText::new(&r.name).font(semibold(15.0)).color(p.text)).truncate())
                        .on_hover_text(&r.name);
                },
                |ui| {
                    if widgets::icon(ui, &p, "🗑", "Remover").clicked() {
                        self.delete = Some(DeleteDialog { id: r.id, name: r.name.clone(), delete_files: false });
                    }
                    if widgets::icon(ui, &p, "📂", "Abrir pasta").clicked() {
                        open_in_explorer(&r.open_path, &r.folder);
                    }
                    match r.status {
                        Status::Paused | Status::Done | Status::Error => {
                            let tip = if r.status == Status::Done { "Voltar a semear" } else { "Retomar" };
                            if widgets::icon(ui, &p, "▶", tip).clicked() {
                                self.engine.resume(r.id);
                            }
                        }
                        Status::Downloading | Status::Seeding => {
                            if widgets::icon(ui, &p, "⏸", "Pausar").clicked() {
                                self.engine.pause(r.id);
                            }
                        }
                        Status::Checking => {}
                    }
                    ui.add_space(4.0);
                    widgets::badge(ui, status_label(r.status), strong, soft);
                },
            );

            let bar_color = match r.status {
                Status::Checking => p.faint,
                Status::Paused => p.warning,
                _ => strong,
            };
            widgets::progress(ui, r.progress, bar_color, p.track);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                let m = |s: String| RichText::new(s).size(12.5).color(p.muted);
                let size_line = format!(
                    "{} de {} · {}",
                    util::bytes(r.done_bytes),
                    util::bytes(r.total_bytes),
                    util::percent(r.progress)
                );
                match r.status {
                    Status::Downloading => {
                        ui.label(m(size_line));
                        ui.label(RichText::new(format!("⬇ {}", util::speed(r.down_bps))).size(12.5).color(p.accent));
                        ui.label(m(format!("⬆ {}", util::speed(r.up_bps))));
                        if let Some(eta) = r.eta_secs {
                            ui.label(m(format!("falta {}", util::duration(eta))));
                        } else if r.peers == 0 && r.do_site {
                            ui.label(m("baixando direto do site…".into()));
                        } else if r.peers == 0 {
                            ui.label(m("procurando pares…".into()));
                        }
                        ui.label(m(format!("{} ({} seeds)", pares(r.peers), r.seeds)));
                    }
                    Status::Seeding => {
                        ui.label(m(util::bytes(r.total_bytes)));
                        ui.label(RichText::new(format!("⬆ {}", util::speed(r.up_bps))).size(12.5).color(p.success));
                        ui.label(m(format!("razão {}", util::decimal(r.ratio() as f64, 2))));
                        ui.label(m(pares(r.peers)));
                    }
                    Status::Done => {
                        ui.label(m(format!("{} · pronto", util::bytes(r.total_bytes))));
                        ui.label(m(format!("📁 {}", r.folder.display())));
                    }
                    Status::Paused => {
                        ui.label(m(size_line));
                    }
                    Status::Checking => {
                        ui.label(m(format!("Verificando arquivos… {}", util::percent(r.progress))));
                    }
                    Status::Error => {
                        ui.label(
                            RichText::new(r.error.clone().unwrap_or_else(|| "Erro desconhecido".into()))
                                .size(12.5)
                                .color(p.danger),
                        );
                    }
                }
            });
        }))
        .response;

        if card.double_clicked() {
            open_in_explorer(&r.open_path, &r.folder);
        }
        card.context_menu(|ui| {
            ui.set_min_width(180.0);
            match r.status {
                Status::Downloading | Status::Seeding => {
                    if ui.button("⏸  Pausar").clicked() {
                        self.engine.pause(r.id);
                        ui.close();
                    }
                }
                Status::Paused | Status::Done | Status::Error => {
                    if ui.button("▶  Retomar").clicked() {
                        self.engine.resume(r.id);
                        ui.close();
                    }
                }
                Status::Checking => {}
            }
            if ui.button("📂  Abrir pasta").clicked() {
                open_in_explorer(&r.open_path, &r.folder);
                ui.close();
            }
            if ui.button("📋  Copiar nome").clicked() {
                ui.ctx().copy_text(r.name.clone());
                ui.close();
            }
            ui.separator();
            if ui.button("🗑  Remover…").clicked() {
                self.delete = Some(DeleteDialog { id: r.id, name: r.name.clone(), delete_files: false });
                ui.close();
            }
        });
    }

    fn toasts(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let p = self.pal;
        egui::Area::new(Id::unique("toasts"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -46.0))
            .order(egui::Order::Foreground)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.with_layout(Layout::bottom_up(Align::Max), |ui| {
                    for t in self.toasts.iter().rev().take(4) {
                        let (fg, glyph) = match t.kind {
                            ToastKind::Info => (p.accent, "ℹ"),
                            ToastKind::Success => (p.success, "✔"),
                            ToastKind::Error => (p.danger, "⚠"),
                        };
                        Frame::new()
                            .fill(p.card)
                            .stroke(Stroke::new(1.0, p.border))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(14, 10))
                            .shadow(egui::Shadow {
                                offset: [0, 4],
                                blur: 16,
                                spread: 0,
                                color: Color32::from_black_alpha(if p.dark { 120 } else { 30 }),
                            })
                            .show(ui, |ui| {
                                ui.set_max_width(360.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(glyph).color(fg));
                                    ui.add(egui::Label::new(RichText::new(&t.text).color(p.text)).wrap());
                                });
                            });
                        ui.add_space(6.0);
                    }
                });
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn drop_overlay(&self, ctx: &egui::Context) {
        if ctx.input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let p = self.pal;
        let rect = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::unique("drop")));
        painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(150));
        let inner = rect.shrink(28.0);
        painter.rect_stroke(inner, CornerRadius::same(20), Stroke::new(2.0, p.accent), egui::StrokeKind::Inside);
        painter.text(inner.center(), Align2::CENTER_CENTER, "Solte para adicionar", semibold(24.0), Color32::WHITE);
    }

    // ------------------------------------------------------------ diálogos

    fn add_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.add.take() else { return };
        let p = self.pal;
        let mut close = false;
        let mut next_stage: Option<AddStage> = None;
        let mut start: Option<(Resolved, PathBuf, bool)> = None;
        let mut resolve: Option<Source> = None;

        let modal = egui::Modal::new(Id::unique("adicionar"))
            .frame(dialog_frame(&p))
            .show(ctx, |ui| {
                ui.set_width(540.0);
                match &mut dlg.stage {
                    AddStage::Input { text, error, focus } => {
                        ui.label(RichText::new("Adicionar torrent").font(semibold(19.0)));
                        ui.label(RichText::new("Cole um link magnet, um link para um .torrent, ou escolha o arquivo.").color(p.muted));
                        ui.add_space(6.0);
                        let te = ui.add(
                            TextEdit::singleline(text)
                                .hint_text("magnet:?xt=urn:btih:…")
                                .desired_width(f32::INFINITY)
                                .margin(Margin::symmetric(10, 8)),
                        );
                        if *focus {
                            te.request_focus();
                            *focus = false;
                        }
                        if te.changed() {
                            *error = None;
                        }
                        let enter = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if let Some(e) = error {
                            ui.label(RichText::new(e.as_str()).size(12.5).color(p.danger));
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if widgets::secondary(ui, "📄  Escolher arquivo .torrent…").clicked()
                                && let Some(path) = rfd::FileDialog::new()
                                    .add_filter("Arquivo torrent", &["torrent"])
                                    .set_title("Escolher arquivo .torrent")
                                    .pick_file()
                            {
                                resolve = Some(Source::File(path));
                            }
                        });
                        ui.add_space(10.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let go = widgets::primary(ui, &p, "Continuar").clicked() || enter;
                            if widgets::secondary(ui, "Cancelar").clicked() {
                                close = true;
                            }
                            if go {
                                match Source::parse(text) {
                                    Some(src) => resolve = Some(src),
                                    None if text.trim().is_empty() => *error = Some("Cole um link primeiro.".into()),
                                    None => *error = Some("Isso não parece um link magnet nem um .torrent.".into()),
                                }
                            }
                        });
                    }
                    AddStage::Resolving { label, .. } => {
                        ui.label(RichText::new("Buscando informações").font(semibold(19.0)));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(18.0).color(p.accent));
                            ui.add(egui::Label::new(RichText::new(label.as_str()).font(semibold(14.0))).truncate());
                        });
                        ui.label(
                            RichText::new("Com links magnet, o Maré pergunta aos outros computadores quais arquivos existem. Pode levar alguns segundos.")
                                .size(12.5)
                                .color(p.muted),
                        );
                        ui.add_space(10.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::secondary(ui, "Cancelar").clicked() {
                                close = true;
                            }
                        });
                    }
                    AddStage::Files(r) => {
                        if let Some(s) = files_stage(ui, &p, r, &mut dlg.folder, &mut dlg.paused, &mut dlg.error) {
                            match s {
                                FilesAction::Cancel => close = true,
                                FilesAction::Start => {
                                    start = Some(((**r).clone(), dlg.folder.clone(), dlg.paused));
                                }
                            }
                        }
                    }
                    AddStage::Failed { message, source } => {
                        ui.label(RichText::new("Não deu certo").font(semibold(19.0)).color(p.danger));
                        ui.add_space(4.0);
                        ui.add(egui::Label::new(RichText::new(message.as_str()).color(p.text)).wrap());
                        ui.add_space(10.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if let Some(src) = source.clone()
                                && widgets::primary(ui, &p, "Tentar de novo").clicked()
                            {
                                resolve = Some(src);
                            }
                            if widgets::secondary(ui, "Fechar").clicked() {
                                close = true;
                            }
                        });
                    }
                    AddStage::Already(name) => {
                        ui.label(RichText::new("Já está na lista").font(semibold(19.0)));
                        ui.add(egui::Label::new(RichText::new(format!("“{name}” já está nos seus downloads.")).color(p.muted)).wrap());
                        ui.add_space(10.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::primary(ui, &p, "Ok").clicked() {
                                close = true;
                            }
                        });
                    }
                }
            });

        if modal.should_close() {
            close = true;
        }
        if let Some(src) = resolve {
            let req = self.next_req;
            self.next_req += 1;
            self.engine.resolve(req, src.clone());
            next_stage = Some(AddStage::Resolving { req, label: src.label(), source: src });
        }
        if let Some((r, folder, paused)) = start {
            if folder != self.settings.pasta_downloads {
                self.settings.pasta_downloads = folder.clone();
                self.save_soon();
            }
            self.engine.add(r, folder, paused);
            close = true;
        }
        if let Some(s) = next_stage {
            dlg.stage = s;
        }
        self.add = Some(dlg);
        if close {
            self.close_add();
        }
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.delete.take() else { return };
        let p = self.pal;
        let mut done = false;
        let modal = egui::Modal::new(Id::unique("remover")).frame(dialog_frame(&p)).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new("Remover da lista?").font(semibold(19.0)));
            ui.add(egui::Label::new(RichText::new(&dlg.name).color(p.muted)).truncate());
            ui.add_space(6.0);
            ui.checkbox(&mut dlg.delete_files, "Apagar também os arquivos baixados");
            if dlg.delete_files {
                ui.label(RichText::new("Os arquivos vão ser apagados do disco. Isso não dá para desfazer.").size(12.5).color(p.danger));
            } else {
                ui.label(RichText::new("Os arquivos continuam na pasta.").size(12.5).color(p.muted));
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::danger(ui, &p, "Remover").clicked() {
                    self.engine.delete(dlg.id, dlg.delete_files);
                    done = true;
                }
                if widgets::secondary(ui, "Cancelar").clicked() {
                    done = true;
                }
            });
        });
        if !done && !modal.should_close() {
            self.delete = Some(dlg);
        }
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let p = self.pal;
        let mut changed = false;
        let mut copied = false;
        let mut close = false;
        if self.adaptadores.0.elapsed() > Duration::from_secs(2) {
            self.adaptadores = (Instant::now(), vpn::listar());
        }
        let modal = egui::Modal::new(Id::unique("config")).frame(dialog_frame(&p)).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(RichText::new("Configurações").font(semibold(19.0)));
            ui.add_space(8.0);

            // Numa janela baixa as opções rolam e o botão "Pronto" continua à vista.
            let altura = ctx.content_rect().height() - 170.0;
            ScrollArea::vertical().max_height(altura).auto_shrink([false, true]).show(ui, |ui| {
                widgets::section(ui, &p, "PASTA PADRÃO DOS DOWNLOADS");
                if folder_picker(ui, &p, &mut self.settings.pasta_downloads) {
                    changed = true;
                }

                ui.add_space(8.0);
                widgets::section(ui, &p, "DEPOIS DE BAIXAR");
                changed |= ui.checkbox(&mut self.settings.semear_depois, "Continuar compartilhando (semear)").changed();
                ui.label(RichText::new("Ajuda outras pessoas a baixarem o mesmo arquivo. Desligado, o download para ao terminar.").size(12.0).color(p.muted));
                changed |= ui.checkbox(&mut self.settings.notificar, "Avisar no Windows quando um download terminar").changed();

                ui.add_space(8.0);
                changed |= self.opcoes_do_programa(ui);

                ui.add_space(8.0);
                widgets::section(ui, &p, "APARÊNCIA");
                ui.horizontal(|ui| {
                    for (t, label) in [(Tema::Escuro, "Escuro"), (Tema::Claro, "Claro"), (Tema::Sistema, "Igual ao Windows")] {
                        changed |= ui.selectable_value(&mut self.settings.tema, t, label).changed();
                    }
                });

                ui.add_space(8.0);
                widgets::section(ui, &p, "REDE");
                ui.horizontal(|ui| {
                    ui.label("Porta");
                    changed |= ui.add(egui::DragValue::new(&mut self.settings.porta).range(1024..=65535)).changed();
                    ui.label(RichText::new("vale quando o Maré abrir de novo").size(12.0).color(p.muted));
                });

                ui.add_space(8.0);
                if std::mem::take(&mut self.mostrar_vpn) {
                    ui.scroll_to_cursor(Some(Align::Min));
                }
                widgets::section(ui, &p, "VPN");
                let atual = self.settings.vpn_adaptador.clone();
                let mut escolha = atual.clone();
                let titulo = atual.clone().unwrap_or_else(|| "Não exigir VPN".into());
                egui::ComboBox::from_id_salt("vpn").width(320.0).selected_text(titulo).show_ui(ui, |ui| {
                    ui.selectable_value(&mut escolha, None, "Não exigir VPN");
                    for a in &self.adaptadores.1 {
                        let mut texto = format!("{}  ({})", a.nome, a.ip);
                        if a.parece_vpn() {
                            texto.push_str("  🔒");
                        }
                        ui.selectable_value(&mut escolha, Some(a.nome.clone()), texto);
                    }
                    // A VPN escolhida pode estar desligada agora: continua na lista.
                    if let Some(nome) = &atual
                        && !self.adaptadores.1.iter().any(|a| a.nome == *nome)
                    {
                        ui.selectable_value(&mut escolha, atual.clone(), format!("{nome}  (desconectada)"));
                    }
                });
                ui.label(
                    RichText::new(
                        "Conecte a sua VPN e escolha o adaptador dela. Torrents, busca e atualizações passam a usar só ela; se ela cair, tudo para até voltar. Sem VPN, quem baixa o mesmo torrent vê o seu IP.",
                    )
                    .size(12.0)
                    .color(p.muted),
                );
                if let EstadoRede::Vpn(a) = self.engine.rede()
                    && escolha.as_ref() == Some(&a.nome)
                {
                    let (_, cor, explicacao) = situacao_da_vpn(&a.nome, self.engine.ip_visivel(), &p);
                    ui.label(RichText::new(explicacao).size(12.0).color(cor));
                }
                if escolha != atual {
                    self.settings.vpn_adaptador = escolha.clone();
                    self.engine.set_vpn(escolha);
                    // Salva já: se o app fechar em seguida, a escolha não pode se perder.
                    self.settings.save();
                }

                ui.add_space(8.0);
                widgets::section(ui, &p, "ASSISTENTES DE IA (MCP)");
                changed |= ui
                    .checkbox(&mut self.settings.mcp_ativo, "Deixar assistentes como o Claude controlarem o Maré")
                    .changed();
                ui.label(RichText::new("Eles podem ver a lista, adicionar, pausar, retomar, tirar da lista, mudar os limites, buscar torrents e cadastrar fontes. Não podem apagar arquivos.").size(12.0).color(p.muted));
                if self.settings.mcp_ativo && widgets::secondary(ui, "📋  Copiar configuração do MCP").clicked() {
                    ui.ctx().copy_text(crate::mcp::client_config());
                    copied = true;
                }
            });

            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::primary(ui, &p, "Pronto").clicked() {
                    close = true;
                }
            });
        });
        if changed {
            self.save_soon();
        }
        if copied {
            self.toast(ToastKind::Success, "Configuração copiada. Cole no seu assistente.");
        }
        if close || modal.should_close() {
            self.show_settings = false;
        }
    }
}

impl eframe::App for MareApp {
    /// Roda também com a janela escondida ou minimizada.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.segundo_plano(ctx, frame);
        self.handle_events();
        if let Some(erro) = self.controle.sincronizar(&self.engine, &self.settings) {
            self.toast(ToastKind::Error, erro);
        }
        self.refresh();
        if let Some(at) = self.save_at
            && Instant::now() >= at
        {
            self.settings.save();
            self.save_at = None;
        }
        ctx.request_repaint_after(Duration::from_millis(if self.oculta { 1000 } else { 500 }));
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.update_theme(&ctx);
        if self.oculta {
            // Ao nascer em segundo plano: o eframe mostra a janela depois do primeiro quadro.
            esconder(&ctx);
            return;
        }
        self.handle_input(&ctx);
        if self.add.is_none()
            && let Some(next) = self.queue.pop_front()
        {
            self.open_add(Some(next));
        }

        self.top_bar(ui);
        self.status_bar(ui);
        self.side_bar(ui);
        self.central(ui);

        self.add_dialog(&ctx);
        self.delete_dialog(&ctx);
        self.settings_dialog(&ctx);
        self.fontes_dialog(&ctx);
        self.toasts(&ctx);
        self.drop_overlay(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
        self.controle.parar();
        self.engine.shutdown();
        // Uma versão pronta que ainda não entrou passa a valer na próxima abertura.
        if !self.trocada && matches!(self.atualizador.estado(), Atualizacao::Pronta(_)) {
            let _ = instalacao::aplicar_nova();
        }
    }
}

// ---------------------------------------------------------------- auxiliares

/// O cadeado verde só aparece quando o IP mudou de verdade.
fn situacao_da_vpn(nome: &str, ip: IpVisivel, p: &Palette) -> (String, Color32, String) {
    match ip {
        IpVisivel::Conferindo => (
            format!("VPN {nome}: conferindo o IP…"),
            p.muted,
            "Vendo qual IP a internet enxerga por este adaptador.".into(),
        ),
        IpVisivel::Escondido(ip) => (
            format!("🔒 VPN {nome}"),
            p.success,
            format!("A internet vê o IP {ip}, diferente do da sua rede normal."),
        ),
        IpVisivel::Exposto(ip) => (
            "⚠ A VPN não esconde o seu IP".into(),
            p.danger,
            format!("Por “{nome}” a internet vê o IP {ip}, o mesmo da sua rede normal. Escolha o adaptador da VPN ou confira a conexão dela."),
        ),
        IpVisivel::SemComparacao(ip) => (
            format!("VPN {nome}: confira o IP"),
            p.warning,
            format!("A internet vê o IP {ip}. Não deu para comparar com o da sua rede normal: confira se este é o da VPN."),
        ),
        IpVisivel::SemInternet => (
            "⚠ A VPN não leva à internet".into(),
            p.danger,
            format!("“{nome}” está no ar, mas nada chega à internet por ele. No Tailscale, é preciso escolher um nó de saída."),
        ),
    }
}

fn notificar(titulo: &str, texto: &str) {
    let (titulo, texto) = (titulo.to_owned(), texto.to_owned());
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new().summary(&titulo).body(&texto).appname("Maré").show();
    });
}

/// Minimiza antes de esconder porque o eframe só para de desenhar com a janela minimizada; só
/// escondida, ela gastaria CPU à toa, dez vezes por segundo.
fn esconder(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
}

/// Tira a janela da tela sem escondê-la. Ao abrir em segundo plano, evita que ela pisque no
/// primeiro quadro, que o eframe sempre mostra.
fn disfarcar(janela: &impl HasWindowHandle, sim: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::RawWindowHandle;
        use windows::Win32::{
            Foundation::HWND,
            Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
        };
        if let Ok(RawWindowHandle::Win32(h)) = janela.window_handle().map(|h| h.as_raw()) {
            let valor = i32::from(sim);
            // SAFETY: a janela está viva e `valor` é o BOOL que o DWMWA_CLOAK espera.
            unsafe {
                let _ = DwmSetWindowAttribute(HWND(h.hwnd.get() as _), DWMWA_CLOAK, (&raw const valor).cast(), 4);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (janela, sim);
}

enum FilesAction {
    Cancel,
    Start,
}

fn files_stage(
    ui: &mut Ui,
    p: &Palette,
    r: &mut Resolved,
    folder: &mut PathBuf,
    paused: &mut bool,
    error: &mut Option<String>,
) -> Option<FilesAction> {
    let mut action = None;
    let total: u64 = r.files.iter().map(|f| f.len).sum();
    let chosen: u64 = r.files.iter().filter(|f| f.selected).map(|f| f.len).sum();
    let n_sel = r.files.iter().filter(|f| f.selected).count();

    ui.horizontal(|ui| {
        ui.label(RichText::new(icon_for(&r.name)).size(20.0).color(p.accent));
        ui.add(egui::Label::new(RichText::new(&r.name).font(semibold(18.0))).truncate());
    });
    let plural = if r.files.len() == 1 { "arquivo" } else { "arquivos" };
    ui.label(
        RichText::new(format!(
            "{} {plural} · {} selecionados de {}",
            r.files.len(),
            util::bytes(chosen),
            util::bytes(total)
        ))
        .color(p.muted),
    );

    if r.files.len() > 1 {
        ui.horizontal(|ui| {
            if ui.small_button("Marcar todos").clicked() {
                r.files.iter_mut().for_each(|f| f.selected = true);
                *error = None;
            }
            if ui.small_button("Desmarcar todos").clicked() {
                r.files.iter_mut().for_each(|f| f.selected = false);
            }
        });
    }

    Frame::new()
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ScrollArea::vertical().max_height(250.0).auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for f in r.files.iter_mut() {
                    egui::Sides::new().truncate().show(
                        ui,
                        |ui| {
                            if ui.checkbox(&mut f.selected, "").changed() {
                                *error = None;
                            }
                            ui.label(RichText::new(icon_for(&f.path)).color(p.muted));
                            ui.add(egui::Label::new(&f.path).truncate()).on_hover_text(&f.path);
                        },
                        |ui| {
                            ui.label(RichText::new(util::bytes(f.len)).size(12.5).color(p.faint));
                        },
                    );
                }
            });
        });

    ui.add_space(6.0);
    widgets::section(ui, p, "SALVAR EM");
    folder_picker(ui, p, folder);
    if let Some(sub) = &r.subfolder {
        ui.label(RichText::new(format!("Os arquivos vão para a subpasta “{sub}”.")).size(12.0).color(p.muted));
    }
    ui.checkbox(paused, "Adicionar pausado");
    if let Some(e) = error {
        ui.label(RichText::new(e.as_str()).size(12.5).color(p.danger));
    }

    ui.add_space(10.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if widgets::primary(ui, p, "⬇  Baixar").clicked() {
            if n_sel == 0 {
                *error = Some("Escolha pelo menos um arquivo.".into());
            } else {
                action = Some(FilesAction::Start);
            }
        }
        if widgets::secondary(ui, "Cancelar").clicked() {
            action = Some(FilesAction::Cancel);
        }
    });
    action
}

/// Campo de pasta com botão "Alterar…". Devolve true se mudou.
fn folder_picker(ui: &mut Ui, p: &Palette, folder: &mut PathBuf) -> bool {
    let mut picked = None;
    let shown = folder.display().to_string();
    let start_dir = folder.clone();
    Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Botão à direita primeiro; o caminho ocupa o resto e é cortado com "…".
            // Altura fixa: centralizado, o layout ocuparia toda a altura livre do diálogo.
            let linha = vec2(ui.available_width(), 30.0);
            ui.allocate_ui_with_layout(linha, Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Alterar…").clicked() {
                    picked = rfd::FileDialog::new()
                        .set_title("Escolher pasta")
                        .set_directory(&start_dir)
                        .pick_folder();
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(RichText::new("📁").color(p.muted));
                    ui.add(egui::Label::new(shown.as_str()).truncate()).on_hover_text(shown.as_str());
                });
            });
        });
    let changed = picked.is_some();
    if let Some(f) = picked {
        *folder = f;
    }
    changed
}

fn limit_slider(ui: &mut Ui, p: &Palette, label: &str, kbps: &mut u32) -> bool {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new(label).size(12.5).color(p.muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(8.0);
            let txt = if *kbps == 0 { "sem limite".to_string() } else { util::speed(*kbps as f64 * 1024.0) };
            ui.label(RichText::new(txt).size(12.5).color(if *kbps == 0 { p.faint } else { p.text }));
        });
    });
    // Escala por passos fixos: mais fácil de acertar do que um controle contínuo.
    const STEPS: [u32; 15] = [0, 64, 128, 256, 512, 1024, 2048, 3072, 5120, 8192, 10240, 20480, 30720, 51200, 102400];
    let mut idx = STEPS.iter().position(|s| *s >= *kbps).unwrap_or(STEPS.len() - 1);
    let resp = ui
        .horizontal(|ui| {
            ui.add_space(8.0);
            ui.spacing_mut().slider_width = ui.available_width() - 16.0;
            ui.add(egui::Slider::new(&mut idx, 0..=STEPS.len() - 1).show_value(false))
        })
        .inner;
    if resp.changed() {
        *kbps = STEPS[idx];
        return true;
    }
    false
}

fn dialog_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(22))
        .shadow(egui::Shadow {
            offset: [0, 10],
            blur: 32,
            spread: 0,
            color: Color32::from_black_alpha(if p.dark { 160 } else { 50 }),
        })
}

fn pares(n: u32) -> String {
    if n == 1 { "1 par".into() } else { format!("{n} pares") }
}

fn status_label(s: Status) -> &'static str {
    match s {
        Status::Checking => "Verificando",
        Status::Downloading => "Baixando",
        Status::Seeding => "Semeando",
        Status::Done => "Concluído",
        Status::Paused => "Pausado",
        Status::Error => "Erro",
    }
}

fn icon_for(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mkv" | "mp4" | "avi" | "mov" | "webm" | "m4v" | "wmv" => "🎬",
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" | "aac" => "🎵",
        "iso" | "img" | "dmg" => "💿",
        "zip" | "rar" | "7z" | "gz" | "xz" | "tar" | "zst" => "📦",
        "jpg" | "jpeg" | "png" | "gif" | "webp" => "🖼",
        "pdf" | "epub" | "txt" | "srt" | "nfo" | "md" => "📄",
        "exe" | "msi" => "⚙",
        _ => "📁",
    }
}

fn open_in_explorer(path: &std::path::Path, folder: &std::path::Path) {
    if path.exists() && path != folder {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("explorer")
                .raw_arg(format!("/select,\"{}\"", path.display()))
                .spawn();
        }
        #[cfg(not(windows))]
        let _ = std::process::Command::new("xdg-open").arg(folder).spawn();
    } else if folder.exists() {
        let _ = std::process::Command::new("explorer").arg(folder).spawn();
    } else if let Some(parent) = folder.parent() {
        let _ = std::process::Command::new("explorer").arg(parent).spawn();
    }
}

/// Pontos do contorno de um retângulo arredondado (para a borda tracejada).
fn rounded_points(rect: egui::Rect, r: f32) -> Vec<egui::Pos2> {
    use std::f32::consts::FRAC_PI_2;
    let corners = [
        (rect.right() - r, rect.top() + r, -FRAC_PI_2),
        (rect.right() - r, rect.bottom() - r, 0.0),
        (rect.left() + r, rect.bottom() - r, FRAC_PI_2),
        (rect.left() + r, rect.top() + r, 2.0 * FRAC_PI_2),
    ];
    let mut pts = Vec::new();
    for (cx, cy, start) in corners {
        for k in 0..=8 {
            let a = start + FRAC_PI_2 * k as f32 / 8.0;
            pts.push(egui::pos2(cx + r * a.cos(), cy + r * a.sin()));
        }
    }
    pts.push(pts[0]);
    pts
}
