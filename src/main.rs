#![cfg_attr(windows, windows_subsystem = "windows")]
mod assistir;
mod atualizacao;
mod escolha;
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
mod glibc;
mod ritmo;
mod sistema;
mod transmitir;
mod ui;

use std::time::{Duration, Instant};

use eframe::egui::{self, Frame, Margin, RichText, Stroke};
use escolha::{FonteAudio, FonteVideo, Qualidade, SELECAO_CANCELADA, fixar_audio, fixar_video, juntar_audio, juntar_video, qualidade_efetiva, reachar_audio, reachar_video, rendicoes};
use moq_ext_egui::{
    egui_wgpu::{RenderState, SurfaceConfig, WgpuConfiguration, WgpuSetup, wgpu},
    egui_wgpu_config,
};
use tokio::{
    runtime::Runtime,
    task::{JoinHandle, JoinSet},
};
use transmitir::{Fontes, Transmissao, Troca};
use ui::{Ceu, LINHA, NOITE};

const LISTAGEM_FALHOU: &str = "Não foi possível listar telas e janelas. Clique em Atualizar listas.";

/// How often the lists are read again while one of them is open: a program is only listed while it plays.
const RELER_MENU: Duration = Duration::from_secs(2);

const LISTAGEM_PARCIAL: &str = "Não foi possível listar todas as telas e janelas. Clique em Atualizar listas.";

/// The alert after a list refresh. An empty video list explains a vanished source by itself,
/// and a failed program list explains a program that is no longer there.
fn avisos_listas(video_vazio: bool, video_sumiu: bool, programa_sumiu: bool, audio_falhou: bool, video_falhou: bool) -> Option<String> {
    let mut avisos = Vec::new();
    if video_vazio {
        avisos.push(LISTAGEM_FALHOU);
    } else {
        if video_falhou {
            avisos.push(LISTAGEM_PARCIAL);
        }
        if video_sumiu {
            avisos.push("A fonte de vídeo escolhida não está mais disponível. Escolha outra.");
        }
    }
    if audio_falhou {
        avisos.push("Não foi possível listar os programas com som.");
        if programa_sumiu {
            avisos.push("O áudio ficou desligado.");
        }
    } else if programa_sumiu {
        avisos.push("O programa de áudio escolhido fechou. O áudio ficou desligado.");
    }
    (!avisos.is_empty()).then(|| avisos.join(" "))
}

/// What happens to the stream being watched when it closes or its link falls back to the relay.
#[derive(Debug, PartialEq)]
enum Fim {
    /// Dial again; the text says what happened.
    Reconectar(&'static str),
    Encerrar(&'static str),
}

/// `fechou` is the age of the last frame once the broadcast has closed; `no_relay` is the relay watch firing.
fn fim_da_sessao(fechou: Option<Duration>, no_relay: bool) -> Option<Fim> {
    match fechou.map(assistir::texto_fim) {
        Some(assistir::CAIU) => Some(Fim::Reconectar(assistir::CAIU)),
        Some(texto) => Some(Fim::Encerrar(texto)),
        None => no_relay.then_some(Fim::Reconectar(assistir::ERRO_RELAY)),
    }
}

/// The alert after a refresh, for the screen and for the list's own memory of it; `None` leaves both.
/// A broadcast failure or start error stays, an earlier list alert is replaced or cleared, and a list
/// warning says nothing about a broadcast already chosen and running.
fn alerta_apos_lista(atual: &Option<String>, da_lista: &Option<String>, novo: Option<String>, transmitindo: bool) -> Option<Option<String>> {
    ((atual.is_none() || atual == da_lista) && !transmitindo).then_some(novo)
}

/// The held broadcast alert, `(lit, seen)`, after reading the broadcast's failure: lit while the current one
/// was not dismissed with "Entendi", so it never shows a failure that is over (the program's sound
/// reconnects by itself).
fn alerta_da_falha(falha: Option<String>, visto: Option<String>) -> (Option<String>, Option<String>) {
    match falha {
        None => (None, None),
        Some(_) if falha == visto => (None, visto),
        Some(_) => (falha, visto),
    }
}

/// The watching strip's line about the own broadcast when no failure holds it: every warning, not only the first.
fn linha_dos_avisos(avisos: Vec<String>) -> String {
    if avisos.is_empty() { "Você está transmitindo.".into() } else { avisos.join(" ") }
}

type Discagem = JoinHandle<Result<assistir::Sessao, String>>;
type Inicio = JoinHandle<Result<Transmissao, String>>;

/// The source picked for the running broadcast.
#[derive(Clone)]
enum Escolha {
    Video(FonteVideo),
    Audio(FonteAudio),
}

/// A menu entry whose id is its source's, not its place: the keyboard's focus follows it when the list is read again.
fn item_de<R>(ui: &mut egui::Ui, chave: impl std::hash::Hash + std::fmt::Debug, conteudo: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let id = ui.make_persistent_id(chave);
    ui.scope_builder(egui::UiBuilder::new().scope_id(id), conteudo).inner
}

/// Stops a dial in flight; one that had just succeeded is closed, not dropped.
async fn abandonar(h: Discagem) {
    h.abort();
    if let Ok(Ok(s)) = h.await {
        s.volume(0);
        s.fechar().await;
    }
}

/// The same for a broadcast start: one that had just succeeded is stopped, not dropped.
async fn desistir_do_inicio(h: Inicio) {
    h.abort();
    if let Ok(Ok(t)) = h.await {
        t.parar().await;
    }
}

fn tela_cheia(ctx: &egui::Context, cheia: bool) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(cheia));
}

fn e_tela_cheia(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().fullscreen.unwrap_or(false))
}

#[derive(PartialEq, Clone, Copy)]
enum Aba {
    Transmitir,
    Assistir,
}

struct App {
    rt: std::sync::Arc<Runtime>,
    render_state: Option<RenderState>,
    aba: Aba,
    fontes: Fontes,
    hw: Option<bool>,
    /// `None` = the chosen source is gone and none has been picked yet.
    video: Option<usize>,
    audio: usize,
    qualidade: Qualidade,
    listas: Option<JoinHandle<(Fontes, bool)>>,
    /// Lives while watching or transmitting.
    tela_acesa: Option<sistema::TelaAcesa>,
    iniciando: Option<Inicio>,
    /// A change of source on the running broadcast: what was picked, and the source being opened.
    trocando: Option<(Escolha, JoinHandle<Result<Troca, String>>)>,
    /// Why the last change was not made, lit until "Entendi".
    alerta_troca: Option<String>,
    /// The quiet read of the lists behind an open menu, and when the last one began.
    relendo: Option<JoinHandle<Fontes>>,
    relida_em: Option<Instant>,
    parando: Option<JoinHandle<()>>,
    /// Closes in flight; the app waits for them on exit, or the broadcaster keeps a ghost viewer.
    fechando: JoinSet<()>,
    transmissao: Option<Transmissao>,
    no_ar_desde: Option<Instant>,
    /// Rate of the top rung of the running broadcast, what each viewer costs in upload.
    kbps_topo: u64,
    copiado: Option<Instant>,
    /// Alert held lit until "Entendi"; `visto_tx` stops the same failure from re-lighting it.
    alerta_tx: Option<String>,
    visto_tx: Option<String>,
    /// The alert of a broadcast that ended by itself, until the lists add their word to it.
    alerta_fim: Option<String>,
    /// The alert the last list refresh raised, so a good refresh can take it away.
    alerta_lista: Option<String>,
    codigo_rx: String,
    conectando: Option<Discagem>,
    /// `conectando` is bringing back a stream that dropped.
    reconectando: bool,
    sessao: Option<assistir::Sessao>,
    view: Option<ui::Video>,
    status_rx: String,
    alerta_rx: Option<String>,
    vigia: ui::VigiaRelay,
    /// `None` = Auto.
    rend_sel: Option<String>,
    /// 0 to 100 %, kept from one stream to the next.
    volume: u8,
    /// Set when the Assistir tab shows idle; the code field takes the focus once.
    foco_codigo: bool,
    atualizacao: atualizacao::Atualizacao,
    /// "Reiniciar agora": `main` reopens the program once the window is gone.
    reiniciar: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl App {
    fn novo(rt: std::sync::Arc<Runtime>, render_state: Option<RenderState>) -> Self {
        Self {
            rt,
            render_state,
            aba: Aba::Transmitir,
            fontes: Fontes { video: vec![], audio: vec![], audio_falhou: false, video_falhou: false },
            hw: None,
            video: Some(0),
            audio: 0,
            qualidade: Qualidade::Alta,
            listas: None,
            tela_acesa: None,
            iniciando: None,
            trocando: None,
            alerta_troca: None,
            relendo: None,
            relida_em: None,
            parando: None,
            fechando: JoinSet::new(),
            transmissao: None,
            no_ar_desde: None,
            kbps_topo: 0,
            copiado: None,
            alerta_tx: None,
            visto_tx: None,
            alerta_fim: None,
            alerta_lista: None,
            codigo_rx: String::new(),
            conectando: None,
            reconectando: false,
            sessao: None,
            view: None,
            status_rx: String::new(),
            alerta_rx: None,
            vigia: ui::VigiaRelay::default(),
            rend_sel: None,
            volume: 100,
            foco_codigo: false,
            atualizacao: atualizacao::Atualizacao::nova(None),
            reiniciar: Default::default(),
        }
    }

    fn atualizar_listas(&mut self) {
        // The full read wins over one behind a menu.
        self.relendo = None;
        if self.listas.is_none() {
            self.listas = Some(self.rt.spawn(async {
                (transmitir::listar_fontes().await, transmitir::hw_disponivel().await)
            }));
        }
    }

    /// Reads the lists again while a menu is open: at once on opening, then every `RELER_MENU`.
    fn reler_no_menu(&mut self, ctx: &egui::Context, aberto: bool) {
        if !aberto {
            self.relida_em = None;
            return;
        }
        // Without the hardware probe, and apart from `listas`: nothing is locked or said.
        if self.relendo.is_none() && self.listas.is_none() && self.relida_em.is_none_or(|i| i.elapsed() >= RELER_MENU) {
            self.relendo = Some(self.rt.spawn(transmitir::listar_fontes()));
            self.relida_em = Some(Instant::now());
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn juntar_fontes(&mut self, f: Fontes) {
        juntar_video(&mut self.fontes.video, &mut self.video, (!f.video_falhou).then_some(f.video));
        juntar_audio(&mut self.fontes.audio, &mut self.audio, (!f.audio_falhou).then_some(f.audio));
    }

    fn poll_releitura(&mut self, ctx: &egui::Context) {
        // Not between a press and its release: the entry under the pointer would become another one.
        if ctx.input(|i| i.pointer.any_down() || i.pointer.any_released()) || !self.relendo.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let Some(h) = self.relendo.take() else { return };
        if let Ok(f) = self.rt.block_on(h)
            && self.listas.is_none()
        {
            self.juntar_fontes(f);
        }
    }

    /// Opens `escolha` while the current source stays on air.
    fn pedir_troca(&mut self, escolha: Escolha) {
        if self.transmissao.is_none() || self.trocando.is_some() {
            return;
        }
        let h = match escolha.clone() {
            Escolha::Video(v) => self.rt.spawn(async move { transmitir::abrir_video(v).await.map(Troca::Video) }),
            Escolha::Audio(a) => self.rt.spawn(async move { transmitir::abrir_audio(a).await.map(Troca::Audio) }),
        };
        self.trocando = Some((escolha, h));
        // The last error is old news, and lit it would hide a new failure of the sound.
        self.alerta_troca = None;
    }

    fn largar_troca(&mut self) {
        if let Some((_, h)) = self.trocando.take() {
            h.abort();
        }
    }

    fn poll_trocando(&mut self) {
        if !self.trocando.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            return;
        }
        let Some((escolha, h)) = self.trocando.take() else { return };
        let r = self.rt.block_on(h).unwrap_or_else(|_| Err("Falha interna.".into()));
        let Some(t) = &mut self.transmissao else { return };
        match r {
            Ok(troca) => match self.rt.block_on(t.trocar(troca)) {
                // The choice only moves to what really went on air.
                Ok(()) => match escolha {
                    Escolha::Video(v) => self.video = Some(fixar_video(&mut self.fontes.video, v)),
                    Escolha::Audio(a) => self.audio = fixar_audio(&mut self.fontes.audio, a),
                },
                Err(m) => self.alerta_troca = Some(format!("A troca não foi feita: {m}")),
            },
            // Whoever closed the system's picker knows it.
            Err(m) if m == SELECAO_CANCELADA => {}
            Err(m) => {
                // On air there is no "Atualizar listas": the menu reads the list again by itself.
                let m = if m == escolha::FONTE_SUMIU { "A janela ou tela escolhida não existe mais. Escolha de novo na lista, que se atualiza sozinha.".into() } else { m };
                self.alerta_troca = Some(format!("A troca não foi feita: {m}"));
            }
        }
    }

    /// "Entendi" on the broadcast alert.
    fn entendi(&mut self) {
        let lido = self.alerta_tx.take();
        // A dismissed switch alert must not make a dismissed sound failure forgotten.
        if lido.is_some() && lido == self.alerta_troca {
            self.alerta_troca = None;
        } else {
            self.visto_tx = lido;
        }
    }

    fn ocupado_tx(&self) -> bool {
        self.iniciando.is_some() || self.parando.is_some() || self.transmissao.is_some()
    }

    /// Transmitting (or starting, or stopping), watching or connecting: the internet is the video's.
    fn ocupado(&self) -> bool {
        self.ocupado_tx() || self.sessao.is_some() || self.conectando.is_some()
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_listas();
        self.poll_iniciando();
        self.poll_releitura(ctx);
        // Before the picture's end is looked at: a new source that is ready saves the broadcast.
        self.poll_trocando();
        if self.parando.as_ref().is_some_and(|h| h.is_finished()) {
            self.parando = None;
        }
        while self.fechando.try_join_next().is_some() {}
        self.poll_conexao(ctx);
        self.poll_sessao(ctx);
        if let Some(fim) = self.transmissao.as_ref().and_then(Transmissao::fim_do_video) {
            // The picture never comes back: end as "Parar" does, or the sound keeps going to whoever watches.
            self.parar_transmissao();
            self.alerta_tx = Some(fim.clone());
            self.alerta_fim = Some(fim);
            // The chosen source may have gone with it.
            self.atualizar_listas();
        }
        if let Some(t) = &self.transmissao {
            let (falha, visto) = alerta_da_falha(t.falha(), self.visto_tx.take());
            (self.alerta_tx, self.visto_tx) = (self.alerta_troca.clone().or(falha), visto);
            // Times the run without a relay here too: a covered window draws nothing, so the UI would not ask.
            t.avisos();
        }
        // Created and dropped here, on the UI thread, as `TelaAcesa` asks.
        let acordado = self.sessao.is_some() || self.transmissao.is_some() || (self.reconectando && self.conectando.is_some());
        if acordado != self.tela_acesa.is_some() {
            self.tela_acesa = acordado.then(|| sistema::TelaAcesa::new(self.rt.handle()));
        }
        let ocupado = self.ocupado();
        self.atualizacao.poll(ocupado, self.rt.handle());
        if self.listas.is_some() || self.iniciando.is_some() || self.trocando.is_some() || self.relendo.is_some() || self.parando.is_some() || self.conectando.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.sessao.is_some() {
            // Needed to notice the end of the stream when no more frames arrive.
            ctx.request_repaint_after(Duration::from_millis(500));
        } else if self.transmissao.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        } else if self.atualizacao.trabalhando() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn poll_listas(&mut self) {
        if !self.listas.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let Some(h) = self.listas.take() else { return };
        // The end that asked for this refresh, its alert still up or not.
        let fim = self.alerta_fim.take();
        // Said by the end itself, so not news here.
        let dito = fim.as_deref().is_some_and(|f| transmitir::FIM_SEM_FONTE.contains(&f));
        let aviso = match self.rt.block_on(h) {
            // On air the menus keep showing what is going out.
            Ok((f, hw)) if self.transmissao.is_some() => {
                self.juntar_fontes(f);
                self.hw = Some(hw);
                None
            }
            Ok((mut f, hw)) => {
                // A listing with no source keeps the last good one and its choice: forgetting them would let the next
                // listing pick the first screen on its own.
                let vazio = f.video.is_empty();
                if vazio {
                    f.video = self.fontes.video.clone();
                }
                // Only the selection moves; a running broadcast keeps what it started with.
                let tinha = self.video.and_then(|i| self.fontes.video.get(i));
                self.video = match tinha {
                    // Closed, says the end: a system id can be handed to another window.
                    Some(_) if vazio && dito => None,
                    Some(antes) => reachar_video(antes, &f.video),
                    None if self.fontes.video.is_empty() && !f.video.is_empty() => Some(0),
                    None => None,
                };
                let video_sumiu = tinha.is_some() && self.video.is_none();
                let antes = self.fontes.audio.get(self.audio).cloned().unwrap_or(FonteAudio::Nenhum);
                self.audio = reachar_audio(&antes, &f.audio);
                let programa_sumiu = matches!(antes, FonteAudio::Programa { .. }) && f.audio.get(self.audio) == Some(&FonteAudio::Nenhum);
                let aviso = avisos_listas(vazio, video_sumiu && !dito, programa_sumiu, f.audio_falhou, f.video_falhou);
                self.fontes = f;
                self.hw = Some(hw);
                aviso
            }
            Err(_) => {
                self.hw = Some(false);
                Some(LISTAGEM_FALHOU.into())
            }
        };
        if let Some(fim) = fim {
            // News of the end: a program that closed with the game would otherwise leave the next broadcast mute
            // without a word. Not left to `alerta_apos_lista`, which keeps quiet while the stop is still running.
            if let Some(aviso) = aviso {
                match &self.alerta_tx {
                    Some(atual) if *atual == fim => self.alerta_tx = Some(format!("{fim} {aviso}")),
                    // "Entendi" was pressed: the news alone.
                    None => {
                        self.alerta_tx = Some(aviso.clone());
                        self.alerta_lista = Some(aviso);
                    }
                    Some(_) => {}
                }
            }
        } else if let Some(novo) = alerta_apos_lista(&self.alerta_tx, &self.alerta_lista, aviso, self.ocupado_tx()) {
            self.alerta_tx = novo.clone();
            self.alerta_lista = novo;
        }
    }

    fn poll_iniciando(&mut self) {
        if !self.iniciando.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let Some(h) = self.iniciando.take() else { return };
        match self.rt.block_on(h) {
            Ok(Ok(t)) => {
                self.transmissao = Some(t);
                self.no_ar_desde = Some(Instant::now());
            }
            // Whoever closed the system's picker knows it: back to idle, no alert.
            Ok(Err(m)) if m == SELECAO_CANCELADA => {}
            Ok(Err(m)) => self.alerta_tx = Some(format!("{} {m}", transmitir::NAO_COMECOU)),
            Err(_) => self.alerta_tx = Some(format!("{} Falha interna.", transmitir::NAO_COMECOU)),
        }
    }

    fn poll_conexao(&mut self, ctx: &egui::Context) {
        if !self.conectando.as_ref().is_some_and(|h| h.is_finished()) {
            return;
        }
        let Some(h) = self.conectando.take() else { return };
        let voltou = std::mem::take(&mut self.reconectando);
        match self.rt.block_on(h).unwrap_or_else(|_| Err("Falha interna ao conectar.".into())) {
            Ok(s) => {
                self.view = Some(ui::Video::novo(ctx, s.frames(), self.render_state.as_ref()));
                self.vigia = ui::VigiaRelay::default();
                if voltou {
                    self.status_rx.clear();
                    s.escolher_rendicao(self.rend_sel.clone());
                    // The bar may have been moved while the dial was on its way.
                    s.volume(self.volume);
                } else {
                    self.rend_sel = None;
                }
                self.sessao = Some(s);
                // The video only shows on this tab, and the person may have left it while connecting.
                self.aba = Aba::Assistir;
            }
            Err(m) => {
                self.alerta_rx = Some(m);
                self.aba = Aba::Assistir;
                self.foco_codigo = true;
                if voltou {
                    // The alert says why; the sentence from the drop would only sit under it.
                    self.status_rx.clear();
                    tela_cheia(ctx, false);
                }
            }
        }
    }

    fn poll_sessao(&mut self, ctx: &egui::Context) {
        let Some(s) = &self.sessao else { return };
        s.acompanhar();
        let no_relay = self.vigia.ver(s.conexao().map(|(relay, _)| relay), Instant::now());
        match fim_da_sessao(s.terminou().then(|| s.sem_imagem_ha()), no_relay) {
            Some(Fim::Reconectar(motivo)) => {
                self.status_rx = motivo.into();
                self.reconectar();
            }
            Some(Fim::Encerrar(texto)) => {
                self.fechar_sessao();
                self.status_rx = texto.into();
                tela_cheia(ctx, false);
            }
            None => {}
        }
    }

    /// Dials the same code again. Full screen, volume and the pinned quality stay as they are.
    fn reconectar(&mut self) {
        self.fechar_sessao();
        let (c, volume) = (self.codigo_rx.clone(), self.volume);
        self.conectando = Some(self.rt.spawn(async move { assistir::reconectar(&c, volume).await }));
        self.reconectando = true;
    }

    fn cancelar_conexao(&mut self, ctx: &egui::Context) {
        if let Some(h) = self.conectando.take() {
            self.fechando.spawn_on(abandonar(h), self.rt.handle());
        }
        self.reconectando = false;
        self.status_rx.clear();
        self.foco_codigo = true;
        tela_cheia(ctx, false);
    }

    fn fechar_sessao(&mut self) {
        self.view = None;
        self.foco_codigo = true;
        if let Some(s) = self.sessao.take() {
            // Silent at once: closing takes a moment and a new session may already be playing.
            s.volume(0);
            self.fechando.spawn_on(s.fechar(), self.rt.handle());
        }
    }

    fn parar_transmissao(&mut self) {
        self.largar_troca();
        if let Some(t) = self.transmissao.take() {
            self.alerta_troca = None;
            self.alerta_tx = None;
            self.visto_tx = None;
            self.no_ar_desde = None;
            self.parando = Some(self.rt.spawn(t.parar()));
        }
    }

    fn copiar_codigo(&mut self, ctx: &egui::Context) {
        if let Some(t) = &self.transmissao {
            ctx.copy_text(t.codigo.clone());
            self.copiado = Some(Instant::now());
        }
    }

    /// The copy button reads "Copiado" for a moment.
    fn copiou(&self) -> bool {
        self.copiado.is_some_and(|c| c.elapsed() < Duration::from_secs(2))
    }

    /// The update line at the bottom of the idle screens. An error alert comes first.
    fn ui_atualizacao(&mut self, ui: &mut egui::Ui) {
        let alerta = self.alerta_tx.is_some() || self.alerta_rx.is_some();
        let Some(aviso) = atualizacao::visivel(self.atualizacao.aviso.as_ref(), self.ocupado(), alerta).cloned() else { return };
        let (texto, rotulo) = aviso.textos();
        // Measured first, as the watching strip is: the text wraps and the panel is as tall as it needs.
        let largura = ui.available_width() - 64.0;
        let botao = ui::largura_botoes(ui, &[rotulo], ui::tam_faixa(largura));
        let fonte = egui::TextStyle::Body.resolve(ui.style());
        let altura = ui.painter().layout(texto.clone(), fonte, ui::CREME, largura - botao).size().y.ceil().max(40.0);
        let mut apertado = false;
        egui::Panel::bottom("atualizacao")
            .exact_size(altura + 16.0)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(NOITE).inner_margin(Margin::symmetric(32, 8)))
            .show(ui, |ui| {
                let r = ui.max_rect();
                ui.painter().hline(ui.clip_rect().x_range(), r.top() - 7.5, Stroke::new(1.0, LINHA));
                apertado = ui::linha_com_botao(ui, &texto, altura, rotulo);
            });
        if apertado {
            match aviso {
                atualizacao::Aviso::Instalada(_) => {
                    // The window closes as usual, `on_exit` included, and `main` opens the new program.
                    self.reiniciar.store(true, std::sync::atomic::Ordering::Relaxed);
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                atualizacao::Aviso::Disponivel(_) => ui.ctx().open_url(egui::OpenUrl::new_tab(atualizacao::PAGINA)),
            }
        }
    }

    /// Title, tabs and version.
    fn ui_abas(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.label(ui::titulo("MKV Live", 20.0));
            ui.add_space(40.0);
            for (a, t) in [(Aba::Transmitir, "Transmitir"), (Aba::Assistir, "Assistir")] {
                if ui::aba(ui, self.aba == a, t).clicked() {
                    self.aba = a;
                    // The video only draws from the next pass on, and hidden it asks for none.
                    ui.ctx().request_repaint();
                    self.foco_codigo = a == Aba::Assistir;
                    // Leaving the tab ends a reconnection: nobody would be there to see it come back.
                    if a != Aba::Assistir && self.reconectando {
                        self.cancelar_conexao(ui.ctx());
                    }
                }
                // The broadcast alert lives on the other tab; say that it is there.
                if a == Aba::Transmitir && self.aba == Aba::Assistir && self.alerta_tx.is_some() {
                    let r = ui.label(ui::titulo("Alerta", 14.0));
                    ui::vivo(ui, &r, egui::accesskit::Live::Polite);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).size(12.0).color(ui::CREME_SUAVE));
            });
        });
    }

    fn ui_transmitir(&mut self, ui: &mut egui::Ui) {
        let ocupado = self.ocupado_tx();
        let video_atual = self.video.and_then(|i| self.fontes.video.get(i)).map(FonteVideo::rotulo);
        // None = probe still running: show no warning yet.
        let (efetiva, aviso) = qualidade_efetiva(self.qualidade, self.hw.unwrap_or(true));
        let carregando = self.listas.is_some();
        let no_ar = self.transmissao.is_some();
        // On air Vídeo and Áudio stay open, to change what is going out.
        let travar_fontes = self.iniciando.is_some() || self.parando.is_some() || self.trocando.is_some();
        let som_falhando = self.transmissao.as_ref().is_some_and(|t| t.falha().is_some());
        let trocando_video = matches!(self.trocando, Some((Escolha::Video(_), _)));
        let trocando_audio = matches!(self.trocando, Some((Escolha::Audio(_), _)));
        let mut pedida = None;
        let mut menu_aberto = false;
        ui.scope(|ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                // Qualidade has short options: fixed, so Vídeo and Áudio keep the room their long labels need.
                let larg_q = 104.0;
                let larg = ((ui.available_width() - 32.0 - larg_q) / 2.0).max(96.0);
                let lendo = || RichText::new("Carregando…").color(ui::CREME_SUAVE);
                let trocando = || RichText::new("Trocando…").color(ui::CREME_SUAVE);
                ui::travados(ui, travar_fontes, |ui| _ = ui.vertical(|ui| {
                    ui.set_max_width(larg);
                    let nome = ui::rotulo(ui, "Vídeo").id;
                    let r = egui::ComboBox::from_id_salt("video")
                        .width(larg)
                        .truncate()
                        .selected_text(match &video_atual {
                            _ if trocando_video => trocando(),
                            _ if carregando => lendo(),
                            Some(v) => RichText::new(v.clone()),
                            None => RichText::new("Escolha uma fonte").color(ui::CREME_SUAVE),
                        })
                        .show_ui(ui, |ui| {
                            menu_aberto = true;
                            ui::itens_truncados(ui, larg);
                            for (i, f) in self.fontes.video.iter().enumerate() {
                                let nome = f.rotulo();
                                if item_de(ui, f.chave(), |ui| ui.selectable_label(self.video == Some(i), &nome)).on_hover_text(nome).clicked() {
                                    if no_ar {
                                        // Even the current one: the system's picker may give another window for it.
                                        pedida = Some(Escolha::Video(f.clone()));
                                    } else {
                                        self.video = Some(i);
                                    }
                                }
                            }
                        })
                        .response
                        .labelled_by(nome);
                    if let Some(v) = &video_atual {
                        r.on_hover_text(v);
                    }
                }));
                ui::travados(ui, travar_fontes, |ui| _ = ui.vertical(|ui| {
                    ui.set_max_width(larg);
                    let nome = ui::rotulo(ui, "Áudio").id;
                    let atual = self.fontes.audio.get(self.audio).map(FonteAudio::rotulo);
                    let r = egui::ComboBox::from_id_salt("audio")
                        .width(larg)
                        .truncate()
                        .selected_text(match &atual {
                            _ if trocando_audio => trocando(),
                            _ if carregando => lendo(),
                            a => RichText::new(a.clone().unwrap_or_default()),
                        })
                        .show_ui(ui, |ui| {
                            menu_aberto = true;
                            ui::itens_truncados(ui, larg);
                            for (i, f) in self.fontes.audio.iter().enumerate() {
                                let item = egui::Button::selectable(self.audio == i, f.rotulo());
                                // The "Sistema todo" warning is a sentence: it wraps, names truncate.
                                let item = if *f == FonteAudio::Sistema { item.wrap() } else { item };
                                if item_de(ui, f.chave(), |ui| ui.add(item)).on_hover_text(f.rotulo()).clicked() {
                                    if !no_ar {
                                        self.audio = i;
                                    } else if self.audio != i || som_falhando {
                                        pedida = Some(Escolha::Audio(f.clone()));
                                    }
                                }
                            }
                            let nota = RichText::new("Só aparecem os programas que estão tocando som.").size(12.0).color(ui::CREME_SUAVE);
                            ui.add(egui::Label::new(nota).wrap());
                        })
                        .response
                        .labelled_by(nome);
                    if let Some(a) = atual {
                        r.on_hover_text(a);
                    }
                }));
                ui::travados(ui, ocupado, |ui| _ = ui.vertical(|ui| {
                    ui.set_max_width(larg_q);
                    let nome = ui::rotulo(ui, "Qualidade").id;
                    egui::ComboBox::from_id_salt("qualidade")
                        .width(larg_q)
                        .selected_text(if efetiva == Qualidade::Alta { "Alta" } else { "Média" })
                        .show_ui(ui, |ui| {
                            // Marked by what will be used, which without a hardware encoder is not what was asked.
                            ui.add_enabled_ui(self.hw != Some(false), |ui| {
                                if ui.selectable_label(efetiva == Qualidade::Alta, "Alta").clicked() {
                                    self.qualidade = Qualidade::Alta;
                                }
                            });
                            if ui.selectable_label(efetiva == Qualidade::Media, "Média").clicked() {
                                self.qualidade = Qualidade::Media;
                            }
                        })
                        .response
                        .labelled_by(nome);
                }));
            });
        });
        self.reler_no_menu(ui.ctx(), menu_aberto);
        if let Some(e) = pedida {
            self.pedir_troca(e);
        }
        // The closed select truncates the label, so the call-voice warning gets its own full line.
        if let Some(a @ FonteAudio::Sistema) = self.fontes.audio.get(self.audio) {
            ui.label(RichText::new(a.rotulo()).size(12.0));
        }
        ui.add_space(16.0);

        let mut parar = false;
        let mut copiar = false;
        let mut iniciar = false;
        let mut atualizar = false;
        let mut cancelar = false;
        let copiou = self.copiou();
        ui::painel(ui, |ui| {
            if let Some(t) = &self.transmissao {
                let desde = self.no_ar_desde.map(|i| i.elapsed()).unwrap_or_default();
                ui::ceu(ui, Ceu::AoVivo, "AO VIVO", 128.0);
                // Buttons share the status row so they stay in view however long the code wraps.
                ui.horizontal(|ui| {
                    let rotulo = if copiou { "Copiado" } else { "Copiar" };
                    let reservado = ui::largura_botoes(ui, &[rotulo, "Parar"], 18.0);
                    // What is left of the row; the text wraps in it, so the upload note fits a narrow window.
                    ui::antes_dos_botoes(ui, reservado, 40.0, |ui| {
                        // Stays after "Entendi" so the sign never claims a stream that is not going out.
                        if t.falha().is_some() {
                            ui.label(ui::titulo("sem áudio", 18.0));
                        }
                        ui.add(egui::Label::new(ui::texto_no_ar(desde, t.assistindo(), self.kbps_topo)).wrap());
                    });
                    copiar = ui::primario(ui, rotulo).clicked();
                    parar = ui::clicou(&ui::secundario(ui, "Parar"));
                });
                for aviso in t.avisos() {
                    let r = ui.label(aviso);
                    ui::vivo(ui, &r, egui::accesskit::Live::Polite);
                }
                let maximo = if ui.available_width() > 800.0 { 40.0 } else { 28.0 };
                let tam = ui::tam_codigo(ui, &t.codigo, ui.available_width(), maximo);
                ui.add(egui::Label::new(ui::job_codigo(&t.codigo, tam, ui.available_width())));
                ui.label(RichText::new("Quem tem o código vê a transmissão e o endereço (IP) deste PC.").size(12.0).color(ui::CREME_SUAVE));
            } else {
                let (estado, palavra) = if self.parando.is_some() {
                    (Ceu::Conectando, "PARANDO")
                } else if self.iniciando.is_some() {
                    (Ceu::Conectando, "CONECTANDO")
                } else {
                    (Ceu::Pronto, "PRONTO")
                };
                ui::ceu(ui, estado, palavra, 128.0);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if self.iniciando.is_some() {
                        cancelar = ui::clicou(&ui::secundario(ui, "Cancelar"));
                    } else {
                        // Locked until the hardware probe answers and a video source is chosen.
                        ui::travados(ui, ocupado || carregando || self.hw.is_none() || self.video.is_none(), |ui| {
                            iniciar = ui::clicou(&ui::primario(ui, "Transmitir"));
                        });
                        ui::travados(ui, ocupado, |ui| {
                            atualizar = ui::secundario(ui, "Atualizar listas").clicked();
                        });
                    }
                });
            }
        });
        if copiar {
            self.copiar_codigo(ui.ctx());
        }
        if atualizar {
            self.atualizar_listas();
        }
        if cancelar && let Some(h) = self.iniciando.take() {
            self.fechando.spawn_on(desistir_do_inicio(h), self.rt.handle());
        }
        if iniciar {
            if let (Some(v), Some(a)) = (self.video.and_then(|i| self.fontes.video.get(i)).cloned(), self.fontes.audio.get(self.audio).cloned()) {
                self.alerta_tx = None;
                self.visto_tx = None;
                self.kbps_topo = rendicoes(efetiva, (1920, 1080)).first().map_or(0, |r| r.kbps);
                self.iniciando = Some(self.rt.spawn(transmitir::iniciar(v, a, efetiva, self.hw == Some(true))));
            } else {
                self.alerta_tx = Some("Nenhuma fonte disponível.".into());
            }
        }
        if parar {
            self.parar_transmissao();
        }
        if let Some(m) = &self.alerta_tx
            && ui::alerta(ui, m)
        {
            self.entendi();
        }
        if let Some(a) = aviso {
            ui.label(a);
        }
    }

    fn ui_assistir(&mut self, ui: &mut egui::Ui) {
        let livre = self.conectando.is_none();
        let (ceu, palavra) = match (livre, self.reconectando) {
            (true, _) => (Ceu::Pronto, "PRONTO"),
            (false, false) => (Ceu::Conectando, "CONECTANDO"),
            (false, true) => (Ceu::Conectando, "RECONECTANDO"),
        };
        let mut assistir = false;
        let mut cancelar = false;
        ui::painel(ui, |ui| {
            ui::ceu(ui, ceu, palavra, 128.0);
            ui.add_space(8.0);
            let nome = ui::rotulo(ui, "Código").id;
            ui.horizontal(|ui| {
                let rotulo = if livre { "Assistir" } else { "Cancelar" };
                let reservado = ui::largura_botoes(ui, &[rotulo], 18.0);
                let mut enter = false;
                // The field takes exactly what the button leaves.
                ui::antes_dos_botoes(ui, reservado, 40.0, |ui| {
                    ui::travados(ui, !livre, |ui| {
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut self.codigo_rx)
                                // Inter's `calt` draws the "x" between two numbers as "×".
                                .font(egui::TextStyle::Monospace)
                                .desired_width(ui.available_width())
                                .align(egui::Align2::LEFT_CENTER)
                                .margin(Margin::symmetric(16, 0))
                                .min_size(egui::vec2(0.0, 40.0)),
                        );
                        r.clone().labelled_by(nome);
                        ui::colar_codigo(ui, &r, &mut self.codigo_rx);
                        if livre {
                            ui::menu_colar(&r, &self.codigo_rx);
                        }
                        if livre && std::mem::take(&mut self.foco_codigo) {
                            r.request_focus();
                        }
                        ui::selecionar_ao_focar(ui, &r, &self.codigo_rx);
                        enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    });
                });
                let botao = if livre { ui::primario(ui, rotulo) } else { ui::secundario(ui, rotulo) };
                assistir = livre && (ui::clicou(&botao) || enter);
                cancelar = !livre && ui::clicou(&botao);
            });
        });
        if cancelar {
            self.cancelar_conexao(ui.ctx());
        }
        if assistir {
            self.status_rx.clear();
            self.alerta_rx = None;
            let c = self.codigo_rx.clone();
            let volume = self.volume;
            self.reconectando = false;
            self.conectando = Some(self.rt.spawn(async move { assistir::conectar(&c, volume).await }));
        }
        if let Some(m) = &self.alerta_rx
            && ui::alerta(ui, m)
        {
            self.alerta_rx = None;
        }
        if !self.status_rx.is_empty() {
            let r = ui.label(&self.status_rx);
            ui::vivo(ui, &r, egui::accesskit::Live::Polite);
        }
    }

    /// Video above a thin strip; the strip stays in full screen.
    fn ui_video(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut parar = false;
        let mut copiar_tx = false;
        let mut parar_tx = false;
        let copiou = self.copiou();
        let mut nova: Option<Option<String>> = None;
        // Own broadcast while watching: this strip is the only place left to see its alert and stop it, and once it
        // ended by itself or did not start, to read why.
        // After "Entendi" a failure still shows, so the line never claims a sound that is not going out.
        let no_ar = self.transmissao.is_some();
        let linha_tx = match &self.transmissao {
            Some(t) => Some(self.alerta_tx.clone().or_else(|| t.falha()).unwrap_or_else(|| linha_dos_avisos(t.avisos()))),
            // Any other alert of that tab is no matter of who only watches.
            None => self.alerta_tx.clone().filter(|a| [transmitir::TERMINOU, transmitir::NAO_COMECOU].iter().any(|p| a.starts_with(p.trim_end_matches('.')))),
        };
        let mut entendi = false;
        if let Some(s) = &self.sessao {
            // The rendition text gets its own wrapped line (its tail says why a pinned quality is not shown);
            // measured first so the panel is exactly as tall as the text needs.
            let mut texto = ui::texto_rendicao(self.rend_sel.as_deref(), s.rendicao_atual().as_deref(), &s.rendicoes());
            let som = s.som();
            if let Some(motivo) = som {
                texto.push_str(&format!(" ({motivo})"));
            }
            let parada = ui::texto_sem_imagem(s.sem_imagem_ha());
            let congelada = parada.is_some();
            let ao_vivo = !congelada && s.rendicao_atual().is_some();
            let fonte = egui::TextStyle::Body.resolve(ui.style());
            let larg_faixa = ui.available_width() - 16.0;
            let com_volume = som.is_none();
            let larg_texto = if com_volume { larg_faixa - ui::LARG_VOLUME } else { larg_faixa };
            let altura_texto = ui.painter().layout(texto.clone(), fonte, ui::CREME, larg_texto).size().y.ceil();
            let altura_texto = if com_volume { altura_texto.max(24.0) } else { altura_texto };
            // The freeze notice is its own line, measured too, so nothing clips.
            let altura_aviso = parada.as_ref().map_or(0.0, |p| {
                4.0 + ui.painter().layout(p.clone(), ui::fonte_aviso(ui), ui::CREME, larg_faixa).size().y.ceil()
            });
            let altura_tx = linha_tx.as_ref().map(|t| {
                let fonte = egui::TextStyle::Body.resolve(ui.style());
                let rotulos = if no_ar { vec![if copiou { "Copiado" } else { "Copiar" }, "Parar transmissão"] } else { vec!["Entendi"] };
                let botoes = ui::largura_botoes(ui, &rotulos, ui::tam_faixa(larg_faixa));
                ui.painter().layout(t.clone(), fonte, ui::CREME, larg_faixa - botoes).size().y.ceil().max(24.0)
            });
            egui::Panel::bottom("faixa")
                .exact_size(6.0 + altura_tx.map_or(0.0, |a| a + 4.0) + altura_texto + altura_aviso + 4.0 + 24.0 + 4.0)
                .show_separator_line(false)
                .frame(Frame::NONE.fill(NOITE).inner_margin(Margin { left: 8, right: 8, top: 6, bottom: 4 }))
                .show(ui, |ui| {
                    // Red line on the strip's top edge, as on Android.
                    let r = ui.max_rect();
                    ui.painter().hline(ui.clip_rect().x_range(), r.top() - 5.0, Stroke::new(2.0, ui::VERMELHO_VIVO));
                    ui.spacing_mut().interact_size.y = 24.0;
                    ui.spacing_mut().item_spacing.y = 4.0;
                    if let (Some(t), Some(altura)) = (&linha_tx, altura_tx) {
                        if no_ar {
                            (copiar_tx, parar_tx) = ui::linha_transmitindo(ui, t, altura, copiou);
                        } else {
                            entendi = ui::linha_com_botao(ui, t, altura, "Entendi");
                        }
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.allocate_ui_with_layout(egui::vec2(larg_texto, altura_texto), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_min_width(larg_texto);
                            let r = ui.label(texto);
                            // Built only while hovered: it copies the frame logs.
                            if r.hovered() {
                                let detalhes = s.detalhes();
                                if !detalhes.is_empty() {
                                    r.on_hover_text(detalhes);
                                }
                            }
                        });
                        if com_volume && ui::volume(ui, &mut self.volume).changed() {
                            s.volume(self.volume);
                        }
                    });
                    if let Some(p) = &parada {
                        ui::aviso_congelada(ui, p);
                    }
                    ui.horizontal(|ui| {
                        // Room for the button and the ping is kept first, so both stay in view in a narrow
                        // window and the ping text never truncates.
                        let tam = ui::tam_faixa(ui.available_width());
                        // A frozen picture drops the ping: it would be the last reading, stale.
                        let ping = match (s.conexao(), congelada) {
                            (Some((false, rtt)), false) => Some(ui::texto_conexao(rtt)),
                            _ => None,
                        };
                        let larg_ping = ping.as_ref().map_or(0.0, |p| {
                            let fonte = egui::TextStyle::Body.resolve(ui.style());
                            ui.painter().layout_no_wrap(p.clone(), fonte, ui::CREME).size().x + ui.spacing().item_spacing.x
                        });
                        let reservado = ui::largura_botoes(ui, &["Parar de assistir"], tam) + larg_ping;
                        ui::antes_dos_botoes(ui, reservado, 24.0, |ui| {
                            let nome = ui.label(RichText::new("Qualidade").size(12.0)).id;
                            egui::ComboBox::from_id_salt("rendicao")
                                .width(96.0)
                                .selected_text(self.rend_sel.as_deref().unwrap_or("Auto"))
                                .show_ui(ui, |ui| {
                                    if ui.selectable_label(self.rend_sel.is_none(), "Auto").clicked() {
                                        nova = Some(None);
                                    }
                                    for n in s.rendicoes() {
                                        if ui.selectable_label(self.rend_sel.as_deref() == Some(&n), &n).clicked() {
                                            nova = Some(Some(n));
                                        }
                                    }
                                })
                                .response
                                .labelled_by(nome);
                            if ao_vivo {
                                // Text, not colour: the sky panel is hidden while watching.
                                ui::morcego(ui, 28.0, ui::VERMELHO_VIVO);
                                ui.label(ui::titulo("AO VIVO", 18.0));
                            }
                        });
                        if let Some(p) = ping {
                            ui.label(p);
                        }
                        parar = ui::clicou(&ui::secundario_tam(ui, "Parar de assistir", tam));
                    });
                });
        }
        if let Some(n) = nova {
            if let Some(s) = &self.sessao {
                s.escolher_rendicao(n.clone());
            }
            self.rend_sel = n;
        }
        if copiar_tx {
            self.copiar_codigo(&ctx);
        }
        if entendi {
            self.entendi();
        }
        if parar_tx {
            self.parar_transmissao();
        }
        if parar {
            self.fechar_sessao();
            tela_cheia(&ctx, false);
            return;
        }
        egui::CentralPanel::default().frame(Frame::NONE.fill(NOITE)).show(ui, |ui| {
            if let Some(view) = self.view.as_mut() {
                let r = ui.add_sized(ui.available_size(), view.imagem().sense(egui::Sense::CLICK));
                if ui::duplo_clique(ui, &r) {
                    tela_cheia(&ctx, !e_tela_cheia(&ctx));
                }
            }
        });
        // Full screen: only the cursor goes away when the mouse rests.
        if e_tela_cheia(&ctx) && !egui::Popup::is_any_open(&ctx) && ctx.input(|i| i.pointer.time_since_last_movement()) > 2.0 {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        // `on_exit` waits for a swap in flight: not behind a window that no longer answers.
        if ctx.input(|i| i.viewport().close_requested()) && self.atualizacao.trocando() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn on_exit(&mut self) {
        self.largar_troca();
        let t = self.transmissao.take();
        let s = self.sessao.take();
        let parando = self.parando.take();
        let iniciando = self.iniciando.take();
        // A start or a dial in flight is aborted, not waited for.
        if let Some(i) = &iniciando {
            i.abort();
        }
        let conectando = self.conectando.take();
        let trocando = self.atualizacao.ao_sair();
        let mut fechando = std::mem::take(&mut self.fechando);
        self.view = None;
        self.tela_acesa = None;
        // One 3 s bound for every close, so a Parar or start in flight still ends cleanly.
        let fechar = async {
            tokio::join!(
                async {
                    if let Some(t) = t {
                        t.parar().await;
                    }
                },
                async {
                    if let Some(s) = s {
                        s.fechar().await;
                    }
                },
                async {
                    if let Some(p) = parando {
                        let _ = p.await;
                    }
                },
                async {
                    if let Some(i) = iniciando {
                        desistir_do_inicio(i).await;
                    }
                },
                async {
                    tokio::join!(async { while fechando.join_next().await.is_some() {} }, async {
                        if let Some(c) = conectando {
                            abandonar(c).await;
                        }
                    });
                    // An aborted dial closes its endpoint in the background.
                    assistir::esperar_desistencias().await;
                },
            );
        };
        // Apart, and longer: ending between the two renames on Windows would leave no program. Its retries take
        // about 2 s each, three at most.
        let _ = self.rt.block_on(async {
            tokio::join!(tokio::time::timeout(Duration::from_secs(3), fechar), async {
                if let Some(h) = trocando {
                    let _ = tokio::time::timeout(Duration::from_secs(8), h).await;
                }
            })
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.tela(ui);
    }
}

impl App {
    fn tela(&mut self, ui: &mut egui::Ui) {
        // With a menu open, Escape only closes the menu.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) && !egui::Popup::is_any_open(ui.ctx()) {
            tela_cheia(ui.ctx(), false);
        }
        if ui.input(|i| i.key_pressed(egui::Key::F11)) {
            tela_cheia(ui.ctx(), !e_tela_cheia(ui.ctx()));
        }
        if self.aba == Aba::Assistir && self.view.is_some() && self.sessao.is_some() {
            self.ui_video(ui);
            ui::anel_foco(ui.ctx());
            return;
        }
        egui::Panel::top("abas")
            .exact_size(48.0)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(NOITE).inner_margin(Margin::symmetric(32, 0)))
            .show(ui, |ui| {
                self.ui_abas(ui);
                // Inside the panel: the central panel's fill would paint over a line on the seam.
                let r = ui.max_rect();
                ui.painter().hline(ui.clip_rect().x_range(), r.bottom() - 0.5, Stroke::new(1.0, LINHA));
            });
        // Before the central panel, which takes what is left: nothing is covered.
        self.ui_atualizacao(ui);
        egui::CentralPanel::default().frame(Frame::NONE.fill(NOITE)).show(ui, |ui| {
            // Scrolls only when a long code or alert does not fit the window. The screen's margin is inside,
            // so the bar runs in it instead of over the content.
            let area = egui::ScrollArea::vertical().auto_shrink(false);
            area.content_margin(Margin { left: 32, right: 32, top: 16, bottom: 16 }).show(ui, |ui| {
                match self.aba {
                    Aba::Transmitir => self.ui_transmitir(ui),
                    Aba::Assistir => self.ui_assistir(ui),
                }
                ui::seguir_foco(ui);
            });
        });
        ui::anel_foco(ui.ctx());
    }
}

fn main() -> eframe::Result {
    // Writes the version inside an official build: `scripts/assinar.sh` refuses to sign a program without it.
    if atualizacao::OFICIAL {
        std::hint::black_box(atualiza::marca!());
    }
    // Read before anything can replace the file.
    let programa = atualiza::caminho_do_programa().ok();
    let reiniciar = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    sistema::preparar();
    let rt = std::sync::Arc::new(Runtime::new().expect("runtime tokio"));
    let _g = rt.enter();
    let rt_app = rt.clone();
    let (programa_app, reiniciar_app) = (programa.clone(), reiniciar.clone());
    let mut wgpu_options = egui_wgpu_config();
    // The library asks only for Vulkan and accepts a software driver; egui's own setup also tries GL.
    if matches!(&wgpu_options.wgpu_setup, WgpuSetup::Existing(s) if s.adapter.get_info().device_type == wgpu::DeviceType::Cpu) {
        wgpu_options = WgpuConfiguration::default();
    }
    // Not the `AutoVsync` of `LOW_LATENCY`: it takes `FifoRelaxed`, which tears a 60 fps picture on a 75 Hz screen.
    wgpu_options.surface = SurfaceConfig { present_mode: wgpu::PresentMode::Fifo, ..SurfaceConfig::LOW_LATENCY };
    let opts = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size([560.0, 416.0])
            .with_app_id("mkv-live")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
                    .expect("icone embutido"),
            ),
        ..Default::default()
    };
    let r = eframe::run_native(
        "MKV Live",
        opts,
        Box::new(move |cc| {
            ui::aplicar_tema(&cc.egui_ctx);
            #[cfg(unix)]
            {
                let ctx = cc.egui_ctx.clone();
                sistema::fechar_com_sinal(rt_app.handle(), move || {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                });
            }
            let mut app = App::novo(rt_app, cc.wgpu_render_state.clone());
            app.atualizar_listas();
            app.atualizacao = atualizacao::Atualizacao::nova(programa_app);
            app.reiniciar = reiniciar_app;
            Ok(Box::new(app))
        }),
    );
    if let Err(erro) = &r {
        sistema::erro_fatal(rt.handle(), &format!("O MKV Live não conseguiu abrir a janela. Atualize o driver da placa de vídeo.\n\n{erro}"));
    }
    // Dropping a runtime waits for its blocking tasks (cpal device open/list), which can hang; bound it.
    drop(_g);
    if let Ok(rt) = std::sync::Arc::try_unwrap(rt) {
        rt.shutdown_timeout(Duration::from_secs(1));
    }
    // "Reiniciar agora": only now, with the window gone and the streams closed.
    if reiniciar.load(std::sync::atomic::Ordering::Relaxed)
        && let Some(programa) = &programa
        && let Err(erro) = atualizacao::reabrir(programa)
    {
        tracing::warn!("Atualização: não deu para reabrir: {erro}");
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avisos_das_listas() {
        assert_eq!(avisos_listas(false, false, false, false, false), None);
        assert_eq!(avisos_listas(true, true, false, false, false).as_deref(), Some(LISTAGEM_FALHOU));
        let m = avisos_listas(false, true, true, false, false).unwrap();
        assert!(m.contains("vídeo") && m.contains("áudio ficou desligado"), "{m}");
        assert_eq!(avisos_listas(false, false, false, true, false).as_deref(), Some("Não foi possível listar os programas com som."));
        // The program is missing because the list failed, not because it closed.
        let m = avisos_listas(false, false, true, true, false).unwrap();
        assert_eq!(m, "Não foi possível listar os programas com som. O áudio ficou desligado.");
        // Screens or windows failed while the other list came: say so, once.
        assert_eq!(avisos_listas(false, false, false, false, true).as_deref(), Some(LISTAGEM_PARCIAL));
        assert_eq!(avisos_listas(true, false, false, false, true).as_deref(), Some(LISTAGEM_FALHOU));
    }

    /// Lights, stays off after "Entendi", goes out with the failure and lights again if it returns.
    #[test]
    fn alerta_da_transmissao_segue_a_falha() {
        let som = || Some("Áudio parou".to_string());
        let video = || Some("vídeo parou".to_string());
        assert_eq!(alerta_da_falha(None, None), (None, None));
        assert_eq!(alerta_da_falha(som(), None), (som(), None));
        // "Entendi": the alert is off and the failure seen.
        assert_eq!(alerta_da_falha(som(), som()), (None, som()));
        // The sound came back, lit or dismissed.
        assert_eq!(alerta_da_falha(None, None), (None, None));
        assert_eq!(alerta_da_falha(None, som()), (None, None));
        // Another failure takes the place of a seen one; back to the seen one, its alert no longer holds.
        assert_eq!(alerta_da_falha(video(), som()), (video(), som()));
        assert_eq!(alerta_da_falha(som(), som()), (None, som()));
    }

    #[test]
    fn faixa_mostra_todos_os_avisos() {
        assert_eq!(linha_dos_avisos(vec![]), "Você está transmitindo.");
        assert_eq!(linha_dos_avisos(vec!["A placa falhou.".into(), "Sem internet.".into()]), "A placa falhou. Sem internet.");
    }

    #[test]
    fn lista_nova_nao_mexe_no_alerta_da_transmissao() {
        let t = |x: &str| Some(x.to_string());
        // A broadcast alert stays, whatever the refresh says.
        assert_eq!(alerta_apos_lista(&t("captura"), &None, None, false), None);
        assert_eq!(alerta_apos_lista(&t("captura"), &t("lista"), t("lista 2"), false), None);
        // With nothing on screen, or an earlier list alert, the new one takes its place or clears it.
        assert_eq!(alerta_apos_lista(&None, &None, t("lista"), false), Some(t("lista")));
        assert_eq!(alerta_apos_lista(&t("lista"), &t("lista"), t("lista 2"), false), Some(t("lista 2")));
        assert_eq!(alerta_apos_lista(&t("lista"), &t("lista"), None, false), Some(None));
        // A broadcast already chosen and running: nothing.
        assert_eq!(alerta_apos_lista(&None, &None, t("lista"), true), None);
    }

    fn app() -> (std::sync::Arc<Runtime>, App, egui::Context) {
        let rt = std::sync::Arc::new(Runtime::new().expect("runtime tokio"));
        (rt.clone(), App::novo(rt, None), egui::Context::default())
    }

    /// Publishes sound and a picture that is over after half a second, with `erro` or cleanly, and polls until the app
    /// has taken the broadcast down.
    fn ate_o_fim(rt: &Runtime, app: &mut App, ctx: &egui::Context, erro: Option<&'static str>) {
        use iroh_live::media::{AudioSource, Error, VideoFormat, VideoSource, video};
        let formato = VideoFormat { size: video::Size::new(640, 360), rate: video::FrameRate::new(60, 1).unwrap() };
        let fonte = VideoSource::spawn("some", formato, move |_| {
            std::thread::sleep(Duration::from_millis(500));
            erro.map_or(Ok(()), |m| Err(Error::device_msg(m)))
        })
        .unwrap();
        let tom = AudioSource::tone(440.0, iroh_live::media::audio::Layout::Stereo).unwrap();
        app.transmissao = Some(rt.block_on(transmitir::publicar(fonte, Some(tom), Qualidade::Media, false)).unwrap());
        let inicio = Instant::now();
        while app.transmissao.is_some() && inicio.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
            app.poll(ctx);
        }
        assert!(app.transmissao.is_none(), "a transmissão segue no ar: {erro:?}");
    }

    /// Sound included: whoever clicked "stop sharing" in the tray thinks everything stopped.
    #[test]
    fn fonte_que_sumiu_encerra_a_transmissao() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        ate_o_fim(&rt, &mut app, &ctx, Some("window closed"));
        assert!(app.parando.is_some(), "pelo mesmo caminho do Parar");
        assert!(app.listas.is_some(), "a fonte sumiu: listas novas");
        let alerta = app.alerta_tx.clone().unwrap();
        assert!(alerta.starts_with("Sua transmissão terminou: a janela "), "{alerta}");
    }

    /// A picture that does not come back, whatever the cause, with the sound still going confuses both sides.
    #[test]
    fn imagem_que_nao_volta_encerra_a_transmissao() {
        for (erro, alerta) in [
            (Some("xyz"), "Sua transmissão terminou. Não deu certo. Detalhe técnico: device failed: xyz"),
            (None, "Sua transmissão terminou."),
        ] {
            let (rt, mut app, ctx) = app();
            let _g = rt.enter();
            ate_o_fim(&rt, &mut app, &ctx, erro);
            assert_eq!(app.alerta_tx.as_deref(), Some(alerta));
        }
    }

    const FONTE_FOI: &str = "A fonte de vídeo escolhida não está mais disponível. Escolha outra.";
    const PROGRAMA_FOI: &str = "O programa de áudio escolhido fechou. O áudio ficou desligado.";

    fn tela(id: &str) -> FonteVideo {
        FonteVideo::Tela { id: id.into(), nome: id.into() }
    }

    fn jogo() -> FonteAudio {
        FonteAudio::Programa { id: "/usr/bin/jogo".into(), nome: "jogo".into() }
    }

    /// Screen "1" and the game's sound are what is chosen.
    fn escolhidos(app: &mut App) {
        app.fontes.video = vec![tela("1")];
        app.fontes.audio = vec![jogo(), FonteAudio::Nenhum];
        app.video = Some(0);
        app.audio = 0;
    }

    /// Lets `video` and `audio` be what the listing asked at the end brings back.
    fn releitura(rt: &Runtime, app: &mut App, ctx: &egui::Context, video: Vec<FonteVideo>, audio: Vec<FonteAudio>) {
        let novas = Fontes { video, audio, audio_falhou: false, video_falhou: false };
        app.listas = Some(rt.spawn(async { (novas, true) }));
        while app.listas.is_some() {
            std::thread::sleep(Duration::from_millis(5));
            app.poll(ctx);
        }
    }

    /// A monitor switched off: the end says only that the capture did not come back, so the list's word is news.
    #[test]
    fn fim_que_nao_diz_que_a_fonte_sumiu_leva_o_aviso_da_lista() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        escolhidos(&mut app);
        ate_o_fim(&rt, &mut app, &ctx, Some("the capture ended and did not reopen in 5 attempts"));
        releitura(&rt, &mut app, &ctx, vec![tela("2")], vec![jogo(), FonteAudio::Nenhum]);
        let fim = "Sua transmissão terminou: a captura parou e não voltou. Transmita de novo.";
        assert_eq!(app.alerta_tx.unwrap(), format!("{fim} {FONTE_FOI}"));
    }

    /// "Entendi" before the lists are back: what was read does not come back, what is new still shows.
    #[test]
    fn alerta_dispensado_nao_volta_e_a_novidade_aparece() {
        let sumiu = "window closed";
        let parou = "the capture ended and did not reopen in 5 attempts";
        for (erro, audio, alerta) in [
            (sumiu, vec![jogo(), FonteAudio::Nenhum], None),
            (sumiu, vec![FonteAudio::Nenhum], Some(PROGRAMA_FOI)),
            (parou, vec![jogo(), FonteAudio::Nenhum], Some(FONTE_FOI)),
        ] {
            let (rt, mut app, ctx) = app();
            let _g = rt.enter();
            escolhidos(&mut app);
            ate_o_fim(&rt, &mut app, &ctx, Some(erro));
            app.visto_tx = app.alerta_tx.take();
            // The stop is over by the time a person clicks: it must not be what keeps the alert away.
            app.parando = None;
            releitura(&rt, &mut app, &ctx, vec![tela("2")], audio);
            assert_eq!(app.alerta_tx.as_deref(), alerta, "{erro}");
        }
    }

    /// Forgetting the choice on a failed refresh would let the next one pick the first screen: the desktop on air
    /// without anyone asking.
    #[test]
    fn lista_que_falha_nao_troca_a_janela_pela_tela() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        let janela = || FonteVideo::Janela { id: "7".into(), nome: "jogo".into() };
        // No good list yet: the start's choice waits for the first one.
        releitura(&rt, &mut app, &ctx, vec![], vec![]);
        releitura(&rt, &mut app, &ctx, vec![tela("1"), janela()], vec![]);
        assert_eq!(app.video, Some(0));
        app.video = Some(1);
        releitura(&rt, &mut app, &ctx, vec![], vec![]);
        assert_eq!(app.alerta_tx.as_deref(), Some(LISTAGEM_FALHOU));
        releitura(&rt, &mut app, &ctx, vec![tela("1"), janela()], vec![]);
        assert_eq!((app.video, app.alerta_tx.as_deref()), (Some(1), None), "a mesma janela");
        releitura(&rt, &mut app, &ctx, vec![], vec![]);
        releitura(&rt, &mut app, &ctx, vec![tela("1")], vec![]);
        assert_eq!((app.video, app.alerta_tx.as_deref()), (None, Some(FONTE_FOI)));

        // The end said the window closed: a listing that fails right after does not bring it back.
        escolhidos(&mut app);
        ate_o_fim(&rt, &mut app, &ctx, Some("window closed"));
        releitura(&rt, &mut app, &ctx, vec![], vec![]);
        assert_eq!(app.video, None, "a janela que fechou");
    }

    /// Inter's `calt` draws the "x" between two numbers as "×": whoever reads a code aloud or types it gets it wrong.
    #[test]
    fn campo_do_codigo_nao_troca_o_x() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        ui::aplicar_tema(&ctx);
        ctx.enable_accesskit();
        for largura in [560.0, 960.0] {
            // The height and the vertical place of the glyph drawn for "x" in what the field shows.
            let mut x_de = |texto: &str| {
                app.codigo_rx = texto.into();
                let entrada = || egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(largura, 416.0))), ..Default::default() };
                for _ in 0..2 {
                    ctx.run_ui(entrada(), |ui| app.ui_assistir(ui)).textures_delta.clear();
                }
                let mut saida = ctx.run_ui(entrada(), |ui| app.ui_assistir(ui));
                saida.textures_delta.clear();
                let glifo = saida.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == texto => t.galley.rows.iter().flat_map(|r| r.glyphs.iter()).find(|g| g.chr == 'x').map(|g| (g.uv_rect.size.y, g.uv_rect.offset.y)),
                    _ => None,
                });
                let nos = saida.platform_output.accesskit_update.expect("accesskit").nodes;
                let campo = nos.iter().find(|(_, n)| n.value() == Some(texto)).and_then(|(_, n)| n.bounds()).expect("o campo");
                let botao = nos.iter().find(|(_, n)| n.label() == Some("ASSISTIR")).and_then(|(_, n)| n.bounds()).expect("o botão");
                assert_eq!((campo.y1 - campo.y0, campo.y0, campo.y1), (40.0, botao.y0, botao.y1), "{largura}");
                assert!(botao.x1 <= f64::from(largura) + 0.5, "{botao:?}");
                glifo.expect("o x no campo")
            };
            assert_eq!(x_de("35x74"), x_de("axb"), "{largura}");
        }
    }

    /// A game that closes takes picture and sound: without the list's word the next broadcast would go out mute.
    #[test]
    fn programa_fechado_e_dito_junto_do_fim() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        escolhidos(&mut app);
        ate_o_fim(&rt, &mut app, &ctx, Some("window closed"));
        let fim = app.alerta_tx.clone().unwrap();
        // Neither the screen nor the program is there any more.
        releitura(&rt, &mut app, &ctx, vec![tela("2")], vec![FonteAudio::Nenhum]);
        // The end already says the source is gone: only the program is news.
        assert_eq!(app.alerta_tx.unwrap(), format!("{fim} O programa de áudio escolhido fechou. O áudio ficou desligado."));
    }

    /// Transmitting and watching at once: the strip is what the person sees when the own broadcast ends by itself.
    #[test]
    fn faixa_de_quem_assiste_diz_por_que_a_transmissao_acabou() {
        use iroh_live::media::{VideoSource, video};
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        ui::aplicar_tema(&ctx);
        ctx.enable_accesskit();
        let padrao = VideoSource::test_pattern(video::Size::new(640, 360), video::FrameRate::new(60, 1).unwrap()).unwrap();
        let outra = rt.block_on(transmitir::publicar(padrao, None, Qualidade::Media, false)).unwrap();
        app.sessao = Some(rt.block_on(assistir::conectar(&outra.codigo, 0)).unwrap());
        let fim = "Sua transmissão terminou. Não deu certo. Detalhe técnico: device failed: capture thread exited before negotiating a format";
        app.alerta_tx = Some(fim.into());
        // The smallest window.
        let tela = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 416.0));
        let mut tempo = 0.0;
        let mut passo = |app: &mut App, events: Vec<egui::Event>| {
            tempo += 0.1;
            let entrada = egui::RawInput { screen_rect: Some(tela), events, time: Some(tempo), ..Default::default() };
            let mut saida = ctx.run_ui(entrada, |ui| app.ui_video(ui));
            saida.textures_delta.clear();
            saida.platform_output.accesskit_update.expect("accesskit").nodes
        };
        // The theme's fonts are only there from the second pass on.
        passo(&mut app, vec![]);
        passo(&mut app, vec![]);
        let nos = passo(&mut app, vec![]);
        let caixa = |texto: &str| nos.iter().find(|(_, n)| n.label().or_else(|| n.value()) == Some(texto)).and_then(|(_, n)| n.bounds());
        let entendi = caixa("ENTENDI").expect("Entendi");
        assert!(caixa(fim).is_some(), "o motivo");
        assert!(caixa("PARAR TRANSMISSÃO").is_none() && caixa("COPIAR").is_none());
        for c in [entendi, caixa(fim).unwrap(), caixa("PARAR DE ASSISTIR").expect("Parar de assistir")] {
            assert!(c.x0 >= 0.0 && c.y0 >= 0.0 && c.x1 <= 560.5 && c.y1 <= 416.5, "{c:?}");
        }
        let p = egui::pos2((entendi.x0 + entendi.x1) as f32 / 2.0, (entendi.y0 + entendi.y1) as f32 / 2.0);
        let botao = |pressed| egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        passo(&mut app, vec![egui::Event::PointerMoved(p), botao(true)]);
        passo(&mut app, vec![botao(false)]);
        assert_eq!((app.alerta_tx.as_deref(), app.visto_tx.as_deref()), (None, Some(fim)));
        app.alerta_tx = Some("Não foi possível listar os programas com som.".into());
        assert!(!passo(&mut app, vec![]).iter().any(|(_, n)| n.label() == Some("ENTENDI")), "não é assunto de quem só assiste");
        // A start that fails while watching shows here at once, not only after "Parar de assistir".
        app.alerta_tx = None;
        app.iniciando = Some(rt.spawn(async { Err("Outra coisa.".to_string()) }));
        while app.iniciando.is_some() {
            std::thread::sleep(Duration::from_millis(5));
            app.poll_iniciando();
        }
        let nos = passo(&mut app, vec![]);
        let falha = "Sua transmissão não começou. Outra coisa.";
        assert!(nos.iter().any(|(_, n)| n.label().or_else(|| n.value()) == Some(falha)), "a falha do início na faixa");
        // Held in one place, so it is not said again on the idle watch screen.
        assert_eq!((app.alerta_tx.as_deref(), app.alerta_rx.as_deref()), (Some(falha), None));
        let sessao = app.sessao.take().unwrap();
        rt.block_on(async {
            sessao.fechar().await;
            outra.parar().await;
        });
    }

    /// 640x480, also with everything half as large again, and the smallest window: the update line fits, gives way
    /// to an error alert and only shows when idle.
    #[test]
    fn aviso_de_atualizacao_cabe() {
        use atualizacao::Aviso;
        use std::sync::atomic::Ordering;
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        ui::aplicar_tema(&ctx);
        ctx.enable_accesskit();
        let mut tempo = 0.0;
        let mut passo = |app: &mut App, tela: egui::Vec2, events: Vec<egui::Event>| {
            tempo += 0.1;
            let tela = egui::Rect::from_min_size(egui::Pos2::ZERO, tela);
            let entrada = egui::RawInput { screen_rect: Some(tela), events, time: Some(tempo), ..Default::default() };
            let mut saida = ctx.run_ui(entrada, |ui| app.tela(ui));
            saida.textures_delta.clear();
            saida.platform_output.accesskit_update.expect("accesskit").nodes
        };
        let achar = |nos: &[(egui::accesskit::NodeId, egui::accesskit::Node)], texto: &str| {
            nos.iter().find(|(_, n)| n.label().or_else(|| n.value()) == Some(texto)).and_then(|(_, n)| n.bounds())
        };
        let instalada = "Versão 9.9.9 instalada. Vale na próxima vez que abrir.";
        for aba in [Aba::Transmitir, Aba::Assistir] {
            app.aba = aba;
            for (largura, altura) in [(640.0, 480.0), (640.0 / 1.5, 480.0 / 1.5), (560.0, 416.0)] {
                for (aviso, texto, botao) in [
                    (Aviso::Instalada("9.9.9".into()), instalada, "REINICIAR AGORA"),
                    (Aviso::Disponivel("9.9.9".into()), "Versão 9.9.9 disponível.", "ABRIR DOWNLOADS"),
                ] {
                    app.atualizacao.aviso = Some(aviso);
                    let tela = egui::vec2(largura, altura);
                    passo(&mut app, tela, vec![]);
                    passo(&mut app, tela, vec![]);
                    let nos = passo(&mut app, tela, vec![]);
                    for c in [achar(&nos, texto).expect(texto), achar(&nos, botao).expect(botao)] {
                        assert!(c.x0 >= 0.0 && c.y0 >= 48.0 && c.x1 <= largura as f64 + 0.5 && c.y1 <= altura as f64 + 0.5, "{c:?} em {tela:?}");
                    }
                }
            }
        }
        let tela = egui::vec2(640.0, 480.0);
        app.aba = Aba::Transmitir;
        app.atualizacao.aviso = Some(Aviso::Instalada("9.9.9".into()));
        for (alerta_tx, alerta_rx) in [(Some("Falhou.".to_string()), None), (None, Some("Falhou.".to_string()))] {
            (app.alerta_tx, app.alerta_rx) = (alerta_tx, alerta_rx);
            passo(&mut app, tela, vec![]);
            assert!(achar(&passo(&mut app, tela, vec![]), instalada).is_none(), "o alerta vem antes");
        }
        (app.alerta_tx, app.alerta_rx) = (None, None);
        app.iniciando = Some(rt.spawn(std::future::pending()));
        passo(&mut app, tela, vec![]);
        assert!(achar(&passo(&mut app, tela, vec![]), "REINICIAR AGORA").is_none(), "ocupado");
        app.iniciando.take().unwrap().abort();
        passo(&mut app, tela, vec![]);
        let c = achar(&passo(&mut app, tela, vec![]), "REINICIAR AGORA").expect("ocioso de novo");
        let p = egui::pos2((c.x0 + c.x1) as f32 / 2.0, (c.y0 + c.y1) as f32 / 2.0);
        let botao = |pressed| egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        assert!(!app.reiniciar.load(Ordering::Relaxed));
        passo(&mut app, tela, vec![egui::Event::PointerMoved(p), botao(true)]);
        passo(&mut app, tela, vec![botao(false)]);
        assert!(app.reiniciar.load(Ordering::Relaxed));
    }

    /// Longer than the 3 s given to the streams: the process must not end between the two renames of a swap.
    #[test]
    fn sair_espera_a_troca() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let (rt, mut app, _) = app();
        let _g = rt.enter();
        let feita = Arc::new(AtomicBool::new(false));
        let marcar = feita.clone();
        app.atualizacao = atualizacao::Atualizacao::em_troca(rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            marcar.store(true, Ordering::Relaxed);
            Ok(())
        }));
        eframe::App::on_exit(&mut app);
        assert!(feita.load(Ordering::Relaxed));
    }

    #[test]
    fn seletor_cancelado_volta_para_pronto_sem_alerta() {
        let (rt, mut app, ctx) = app();
        for (erro, alerta) in [("Seleção de tela cancelada.", None), ("Outra coisa.", Some("Sua transmissão não começou. Outra coisa."))] {
            app.iniciando = Some(rt.spawn(async move { Err(erro.to_string()) }));
            while app.iniciando.is_some() {
                std::thread::sleep(Duration::from_millis(5));
                app.poll(&ctx);
            }
            assert_eq!(app.alerta_tx.as_deref(), alerta, "{erro}");
        }
    }

    fn no_ar(rt: &Runtime, app: &mut App) {
        use iroh_live::media::{VideoSource, video};
        let padrao = VideoSource::test_pattern(video::Size::new(640, 360), video::FrameRate::new(60, 1).unwrap()).unwrap();
        app.transmissao = Some(rt.block_on(transmitir::publicar(padrao, None, Qualidade::Media, false)).unwrap());
    }

    fn ate_a_troca(app: &mut App, ctx: &egui::Context) {
        while app.trocando.is_some() {
            std::thread::sleep(Duration::from_millis(5));
            app.poll(ctx);
        }
    }

    /// Only what really went on air moves the choice; its alert stays until "Entendi".
    #[test]
    fn troca_cancelada_ou_com_erro_mantem_o_que_esta_no_ar() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        escolhidos(&mut app);
        no_ar(&rt, &mut app);
        let pedida = || Escolha::Audio(FonteAudio::Nenhum);
        // No "Atualizar listas" on air: the menu refreshes by itself.
        let sumiu = "A troca não foi feita: A janela ou tela escolhida não existe mais. Escolha de novo na lista, que se atualiza sozinha.";
        for (erro, alerta) in [(SELECAO_CANCELADA, None), (escolha::FONTE_SUMIU, Some(sumiu)), ("Outra coisa.", Some("A troca não foi feita: Outra coisa."))] {
            app.trocando = Some((pedida(), rt.spawn(async move { Err(erro.to_string()) })));
            ate_a_troca(&mut app, &ctx);
            app.poll(&ctx);
            assert_eq!((app.audio, app.alerta_tx.as_deref()), (0, alerta), "{erro}");
            assert!(app.transmissao.is_some());
        }
        app.entendi();
        app.poll(&ctx);
        assert_eq!((app.alerta_tx.as_deref(), app.visto_tx.as_deref()), (None, None));
        // A new request takes the old error away, so it does not hide what happens next.
        app.alerta_troca = Some("velho".into());
        app.pedir_troca(pedida());
        assert_eq!(app.alerta_troca, None);
        app.largar_troca();
        app.trocando = Some((pedida(), rt.spawn(async { Ok(Troca::Audio(None)) })));
        ate_a_troca(&mut app, &ctx);
        assert_eq!((app.audio, app.alerta_tx.as_deref()), (1, None));
        // A pick that left the list meanwhile is put back in it.
        let novo = FonteVideo::Janela { id: "7".into(), nome: "jogo".into() };
        let fonte = iroh_live::media::VideoSource::test_pattern(iroh_live::media::video::Size::new(640, 480), iroh_live::media::video::FrameRate::new(60, 1).unwrap()).unwrap();
        app.trocando = Some((Escolha::Video(novo.clone()), rt.spawn(async move { Ok(Troca::Video(fonte)) })));
        ate_a_troca(&mut app, &ctx);
        assert_eq!(app.video.map(|i| &app.fontes.video[i]), Some(&novo));
    }

    /// The wiring of the Áudio menu on air, with a choice that opens nothing. Never the Vídeo entries: they would
    /// open a capture or the system's picker.
    #[test]
    fn menu_de_audio_no_ar() {
        use egui::accesskit::{Node, NodeId, Role};
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        ui::aplicar_tema(&ctx);
        ctx.enable_accesskit();
        escolhidos(&mut app);
        app.hw = Some(true);
        no_ar(&rt, &mut app);
        let tela = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 416.0));
        let mut tempo = 0.0;
        let mut passo = |app: &mut App, events: Vec<egui::Event>| -> Vec<(NodeId, Node)> {
            tempo += 0.1;
            let entrada = egui::RawInput { screen_rect: Some(tela), events, time: Some(tempo), ..Default::default() };
            let mut saida = ctx.run_ui(entrada, |ui| app.tela(ui));
            saida.textures_delta.clear();
            saida.platform_output.accesskit_update.expect("accesskit").nodes
        };
        let achar = |nos: &[(NodeId, Node)], texto: &str| nos.iter().find(|(_, n)| n.label().or_else(|| n.value()) == Some(texto)).map(|(id, n)| (*id, n.role(), n.bounds().unwrap()));
        let botao = |c: egui::accesskit::Rect, pressed| {
            let pos = egui::pos2((c.x0 + c.x1) as f32 / 2.0, (c.y0 + c.y1) as f32 / 2.0);
            vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }]
        };
        passo(&mut app, vec![]);
        passo(&mut app, vec![]);
        let (_, papel, combo) = achar(&passo(&mut app, vec![]), "Programa: jogo").expect("o campo Áudio");
        assert_eq!(papel, Role::ComboBox);
        passo(&mut app, botao(combo, true));
        passo(&mut app, botao(combo, false));
        passo(&mut app, vec![]);
        let antes = achar(&passo(&mut app, vec![]), "Sem áudio").expect("o menu aberto");
        assert!(app.relendo.is_some(), "o menu aberto pede as listas");

        // The list changes under the menu: the entry keeps its id, so the keyboard's focus goes with it.
        app.fontes.audio.insert(0, FonteAudio::Programa { id: "/usr/bin/navegador".into(), nome: "navegador".into() });
        app.audio = 1;
        passo(&mut app, vec![]);
        let depois = achar(&passo(&mut app, vec![]), "Sem áudio").unwrap();
        assert_eq!(depois.0, antes.0);
        passo(&mut app, botao(depois.2, true));
        passo(&mut app, botao(depois.2, false));
        assert!(matches!(app.trocando, Some((Escolha::Audio(FonteAudio::Nenhum), _))), "o clique pede a troca");
        assert_eq!(app.audio, 1, "a escolha só muda quando vai ao ar");
        app.largar_troca();
        passo(&mut app, vec![]);

        // A reading in flight keeps the window repainting, menu closed or not.
        app.relendo = Some(rt.spawn(std::future::pending()));
        let parado = egui::Context::default();
        let mut atraso = Duration::MAX;
        for _ in 0..4 {
            let mut saida = parado.run_ui(egui::RawInput::default(), |ui| app.poll(ui.ctx()));
            saida.textures_delta.clear();
            atraso = saida.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        assert!(atraso <= Duration::from_millis(100), "{atraso:?}");

        // Not between a press and its release.
        let nova = Fontes { video: vec![], audio: vec![FonteAudio::Sistema, FonteAudio::Nenhum], audio_falhou: false, video_falhou: false };
        let h = rt.spawn(async { nova });
        while !h.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        app.relendo = Some(h);
        for eventos in [botao(combo, true), botao(combo, false)] {
            passo(&mut app, eventos);
            app.poll(&ctx);
            assert!(app.relendo.is_some(), "a lista não muda debaixo do ponteiro");
        }
        passo(&mut app, vec![]);
        app.poll(&ctx);
        assert!(app.relendo.is_none());
    }

    /// A switch never outlives its broadcast, to land on the next one.
    #[test]
    fn troca_depois_de_parar_e_descartada() {
        let (rt, mut app, ctx) = app();
        let _g = rt.enter();
        escolhidos(&mut app);
        no_ar(&rt, &mut app);
        app.trocando = Some((Escolha::Audio(FonteAudio::Nenhum), rt.spawn(std::future::pending())));
        app.parar_transmissao();
        assert!(app.trocando.is_none());
        app.trocando = Some((Escolha::Audio(FonteAudio::Nenhum), rt.spawn(async { Ok(Troca::Audio(None)) })));
        ate_a_troca(&mut app, &ctx);
        assert_eq!((app.audio, app.alerta_tx.as_deref()), (0, None));
    }

    #[test]
    fn queda_reconecta_e_fim_normal_encerra() {
        let s = Duration::from_secs;
        assert_eq!(fim_da_sessao(None, false), None);
        assert_eq!(fim_da_sessao(None, true), Some(Fim::Reconectar(assistir::ERRO_RELAY)));
        assert_eq!(fim_da_sessao(Some(s(38)), false), Some(Fim::Reconectar(assistir::CAIU)));
        assert_eq!(fim_da_sessao(Some(s(4)), false), Some(Fim::Encerrar(assistir::TERMINOU)));
        // A broadcast that ended normally is over, whatever the link reads.
        assert_eq!(fim_da_sessao(Some(s(4)), true), Some(Fim::Encerrar(assistir::TERMINOU)));
    }
}
