//! Tela "Buscar torrents" e o diálogo das fontes.

use eframe::egui::{
    self, Align, CornerRadius, Frame, Id, Layout, Margin, RichText, ScrollArea, TextEdit, Ui,
};
use tokio::task::AbortHandle;

use super::{MareApp, Tela, ToastKind, dialog_frame};
use crate::{
    busca::{self, Fonte, Resultado, sites::SITES},
    engine::Source,
    theme::semibold,
    util, widgets,
};

#[derive(Default)]
pub struct Busca {
    texto: String,
    focar: bool,
    atual: Option<Andamento>,
    fontes: Option<FontesDialog>,
}

/// A última busca feita, com o que já chegou de cada fonte.
struct Andamento {
    req: u64,
    termo: String,
    faltam: usize,
    resultados: Vec<Resultado>,
    falhas: Vec<(String, String)>,
    tarefa: AbortHandle,
}

#[derive(Default)]
struct FontesDialog {
    nome: String,
    url: String,
    chave: String,
    testando: Option<u64>,
    erro: Option<String>,
}

impl Busca {
    pub fn chegou(&mut self, req: u64, fonte: String, result: Result<Vec<Resultado>, String>) {
        let Some(a) = self.atual.as_mut().filter(|a| a.req == req) else { return };
        a.faltam = a.faltam.saturating_sub(1);
        match result {
            Ok(novos) => a.resultados = busca::juntar(std::mem::take(&mut a.resultados).into_iter().chain(novos)),
            Err(e) => a.falhas.push((fonte, e)),
        }
    }
}

impl MareApp {
    pub(super) fn abrir_busca(&mut self) {
        self.tela = Tela::Busca;
        self.busca.focar = true;
    }

    fn buscar(&mut self) {
        let termo = self.busca.texto.trim().to_string();
        let fontes: Vec<Fonte> = self.settings.fontes.iter().filter(|f| f.ativa).cloned().collect();
        if termo.is_empty() || fontes.is_empty() {
            return;
        }
        if let Some(antiga) = self.busca.atual.take() {
            antiga.tarefa.abort();
        }
        let req = self.next_req;
        self.next_req += 1;
        let faltam = fontes.len();
        let tarefa = self.engine.buscar(req, fontes, termo.clone());
        self.busca.atual =
            Some(Andamento { req, termo, faltam, resultados: Vec::new(), falhas: Vec::new(), tarefa });
    }

    pub(super) fn fonte_testada(&mut self, req: u64, result: Result<Fonte, String>) {
        let Some(dlg) = self.busca.fontes.as_mut().filter(|d| d.testando == Some(req)) else { return };
        dlg.testando = None;
        let mut fonte = match result {
            Ok(f) => f,
            Err(e) => {
                dlg.erro = Some(e);
                return;
            }
        };
        if let Some(f) = self.settings.fontes.iter().find(|f| f.url == fonte.url) {
            dlg.erro = Some(format!("Esse endereço já está cadastrado, com o nome “{}”.", f.nome));
            return;
        }
        *dlg = FontesDialog::default();
        fonte.nome = busca::nome_livre(&fonte.nome, &self.settings.fontes);
        self.toast(ToastKind::Success, format!("Fonte “{}” adicionada", fonte.nome));
        self.settings.fontes.push(fonte);
        self.save_soon();
    }

    pub(super) fn tela_busca(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let tem_fonte = self.settings.fontes.iter().any(|f| f.ativa);
        let mut buscar = false;
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let n = self.settings.fontes.len();
                if widgets::secondary(ui, &format!("Fontes ({n})")).clicked() {
                    self.busca.fontes = Some(FontesDialog::default());
                }
                ui.add_enabled_ui(tem_fonte, |ui| {
                    buscar |= widgets::primary(ui, &p, "Buscar").clicked();
                });
                let campo = ui.add(
                    TextEdit::singleline(&mut self.busca.texto)
                        .hint_text("O que você quer baixar?")
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(10, 8)),
                );
                if std::mem::take(&mut self.busca.focar) {
                    campo.request_focus();
                }
                buscar |= campo.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            });
        });
        if buscar {
            self.buscar();
        }
        ui.add_space(8.0);

        if !tem_fonte {
            let (titulo, texto) = if self.settings.fontes.is_empty() {
                ("Adicione uma fonte para buscar", "O Maré procura só onde você escolher: Internet Archive, LinuxTracker, um RSS com torrents, Jackett ou Prowlarr.")
            } else {
                ("Todas as fontes estão desligadas", "Ligue pelo menos uma para buscar.")
            };
            let abrir = vazio(ui, |ui| {
                ui.label(RichText::new(titulo).font(semibold(16.0)).color(p.text));
                ui.label(RichText::new(texto).color(p.muted));
                ui.add_space(8.0);
                widgets::primary(ui, &p, "Abrir fontes").clicked()
            });
            if abrir {
                self.busca.fontes = Some(FontesDialog::default());
            }
            return;
        }
        let Some(a) = &self.busca.atual else { return };

        ui.horizontal(|ui| {
            if a.faltam > 0 {
                ui.add(egui::Spinner::new().size(14.0).color(p.accent));
                let fontes = if a.faltam == 1 { "1 fonte".into() } else { format!("{} fontes", a.faltam) };
                ui.label(RichText::new(format!("Esperando {fontes}…")).size(12.5).color(p.muted));
            }
            if !a.resultados.is_empty() {
                let n = a.resultados.len();
                let s = if n == 1 { "resultado" } else { "resultados" };
                ui.add(egui::Label::new(RichText::new(format!("{n} {s} para “{}”", a.termo)).size(12.5).color(p.muted)).truncate());
            }
        });
        for (fonte, erro) in &a.falhas {
            ui.add(egui::Label::new(RichText::new(format!("⚠ {fonte}: {erro}")).size(12.5).color(p.warning)).wrap());
        }
        if a.resultados.is_empty() {
            if a.faltam == 0 {
                vazio(ui, |ui| {
                    ui.label(RichText::new("Nada encontrado").font(semibold(16.0)).color(p.muted));
                    ui.label(RichText::new(format!("Nenhuma fonte trouxe torrents para “{}”.", a.termo)).color(p.faint));
                });
            }
            return;
        }
        ui.add_space(4.0);

        let mut escolhido: Option<Source> = None;
        ScrollArea::vertical().id_salt(a.req).auto_shrink([false, false]).show_rows(
            ui,
            ALTURA,
            a.resultados.len(),
            |ui, visiveis| {
                for r in &a.resultados[visiveis] {
                    let tamanho = egui::vec2(ui.available_width(), ALTURA);
                    ui.allocate_ui(tamanho, |ui| {
                        if linha(ui, &p, r) {
                            escolhido = Some(r.origem());
                        }
                    });
                }
            },
        );
        if let Some(src) = escolhido {
            self.enqueue(src);
        }
    }

    pub(super) fn fontes_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.busca.fontes.take() else { return };
        let p = self.pal;
        let mut fechar = false;
        let mut mudou = false;
        let mut testar = false;
        let mut pronto = None;
        let mut remover = None;
        let modal = egui::Modal::new(Id::unique("fontes")).frame(dialog_frame(&p)).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(RichText::new("Fontes de busca").font(semibold(19.0)));
            ui.add_space(4.0);
            if self.settings.fontes.is_empty() {
                ui.label(RichText::new("Nenhuma fonte ainda.").color(p.muted));
            }
            let altura = (ctx.content_rect().height() - 490.0).max(80.0);
            ScrollArea::vertical().max_height(altura).auto_shrink([false, true]).show(ui, |ui| {
                for (i, f) in self.settings.fontes.iter_mut().enumerate() {
                    egui::Sides::new().truncate().show(
                        ui,
                        |ui| {
                            mudou |= ui.checkbox(&mut f.ativa, "").on_hover_text("Usar nas buscas").changed();
                            ui.add(egui::Label::new(RichText::new(&f.nome).font(semibold(14.0))).truncate());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{} · {}", f.tipo.nome(), f.servidor())).size(12.5).color(p.muted),
                                )
                                .truncate(),
                            );
                        },
                        |ui| {
                            if widgets::icon(ui, &p, "🗑", "Remover fonte").clicked() {
                                remover = Some(i);
                            }
                        },
                    );
                }
            });

            // Sites que o Maré consulta direto: basta um clique.
            let faltam: Vec<_> =
                SITES.iter().filter(|s| !self.settings.fontes.iter().any(|f| f.tipo == s.tipo)).collect();
            if !faltam.is_empty() {
                ui.add_space(8.0);
                widgets::section(ui, &p, "SITES PRONTOS");
                ui.add_enabled_ui(dlg.testando.is_none(), |ui| {
                    ui.horizontal(|ui| {
                        for s in faltam {
                            if widgets::secondary(ui, &format!("+  {}", s.nome)).on_hover_text(s.descricao).clicked() {
                                pronto = Some(s.url);
                            }
                        }
                    });
                });
            }

            ui.add_space(8.0);
            widgets::section(ui, &p, "ADICIONAR FONTE");
            ui.add_enabled_ui(dlg.testando.is_none(), |ui| {
                let campo = |ui: &mut Ui, texto: &mut String, dica: &str, senha: bool| {
                    ui.add(
                        TextEdit::singleline(texto)
                            .hint_text(dica)
                            .password(senha)
                            .desired_width(f32::INFINITY)
                            .margin(Margin::symmetric(10, 8)),
                    )
                };
                if campo(ui, &mut dlg.url, "Endereço Torznab ou RSS (http://…)", false).changed() {
                    dlg.erro = None;
                }
                campo(ui, &mut dlg.chave, "Chave da API (se a fonte pedir)", true);
                campo(ui, &mut dlg.nome, "Nome (opcional)", false);
            });
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "No Jackett, use “Copy Torznab Feed” e a API Key do topo da página. Num RSS que aceita \
                         pesquisa, escreva {busca} no lugar do texto. Com VPN, só fontes neste computador ou na rede local ficam fora dela.",
                    )
                    .size(12.0)
                    .color(p.muted),
                )
                .wrap(),
            );
            if let Some(e) = &dlg.erro {
                ui.add(egui::Label::new(RichText::new(e).size(12.5).color(p.danger)).wrap());
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if dlg.testando.is_some() {
                    ui.add(egui::Spinner::new().size(18.0).color(p.accent));
                    ui.label(RichText::new("Conferindo…").color(p.muted));
                } else if widgets::primary(ui, &p, "Adicionar fonte").clicked() {
                    testar = true;
                }
                if widgets::secondary(ui, "Fechar").clicked() {
                    fechar = true;
                }
            });
        });
        if let Some(i) = remover {
            self.settings.fontes.remove(i);
            mudou = true;
        }
        if mudou {
            self.save_soon();
        }
        if testar {
            if dlg.url.trim().is_empty() {
                dlg.erro = Some("Cole o endereço da fonte primeiro.".into());
            } else {
                let req = self.next_req;
                self.next_req += 1;
                dlg.erro = None;
                dlg.testando = Some(req);
                self.engine.testar_fonte(req, dlg.nome.clone(), dlg.url.clone(), dlg.chave.clone());
            }
        }
        if let Some(url) = pronto {
            let req = self.next_req;
            self.next_req += 1;
            dlg.erro = None;
            dlg.testando = Some(req);
            self.engine.testar_fonte(req, String::new(), url.into(), String::new());
        }
        if !fechar && !modal.should_close() {
            self.busca.fontes = Some(dlg);
        }
    }
}

const ALTURA: f32 = 58.0;

/// Um resultado. Devolve true se a pessoa quer baixar.
fn linha(ui: &mut Ui, p: &crate::theme::Palette, r: &Resultado) -> bool {
    Frame::new()
        .fill(p.card)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(ALTURA - 18.0);
            // O botão primeiro, à direita; o texto fica com o resto e é cortado com "…".
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let baixar = widgets::secondary(ui, "⬇  Baixar").clicked();
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.add(egui::Label::new(RichText::new(&r.titulo).font(semibold(14.0)).color(p.text)).truncate())
                        .on_hover_text(&r.titulo);
                    let mut partes = Vec::new();
                    partes.extend(r.tamanho.map(util::bytes));
                    partes.extend(r.seeds.map(|n| if n == 1 { "1 seed".into() } else { format!("{n} seeds") }));
                    partes.extend(r.pares.map(|n| format!("{n} baixando")));
                    partes.extend(r.data.clone());
                    partes.push(r.fonte.clone());
                    ui.add(egui::Label::new(RichText::new(partes.join("  ·  ")).size(12.5).color(p.muted)).truncate());
                });
                baixar
            })
            .inner
        })
        .inner
}

fn vazio<R>(ui: &mut Ui, conteudo: impl FnOnce(&mut Ui) -> R) -> R {
    ui.add_space(40.0);
    ui.vertical_centered(conteudo).inner
}
