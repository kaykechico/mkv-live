//! Noite deco look: tokens, theme, fonts and the few widgets the sky panel needs.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, atomic::{AtomicBool, Ordering::SeqCst}},
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Rect,
    Response, RichText, Sense, Shape, Stroke, TextFormat, TextStyle, TextureHandle, Ui,
    FallbackRequest, FontInsert, FontPriority, epaint::text::InsertFontFamily,
    text::{CCursor, CCursorRange, LayoutJob}, vec2,
};
use crate::escolha::parse_codigo;
use iroh_live::media::VideoFrames;
use moq_ext_egui::{FrameView, egui_wgpu::RenderState};
use tokio::task::JoinSet;

pub const NOITE: Color32 = Color32::from_rgb(0x0e, 0x0a, 0x0a);
pub const PAINEL: Color32 = Color32::from_rgb(0x15, 0x0d, 0x0d);
pub const LINHA: Color32 = Color32::from_rgb(0x3d, 0x15, 0x17);
pub const CREME: Color32 = Color32::from_rgb(0xef, 0xe3, 0xc6);
pub const CREME_SUAVE: Color32 = Color32::from_rgb(0xb5, 0x9a, 0x8a);
pub const SANGUE: Color32 = Color32::from_rgb(0x6b, 0x14, 0x16);
pub const VERMELHO: Color32 = Color32::from_rgb(0xb3, 0x19, 0x1d);
/// Lines and indicators only: 4.1:1 on NOITE, under the 4.5:1 text floor.
pub const VERMELHO_VIVO: Color32 = Color32::from_rgb(0xe0, 0x26, 0x2d);
pub const SILHUETA: Color32 = Color32::from_rgb(0x0b, 0x09, 0x09);

const MODULO: f32 = 8.0;
const RAIO: u8 = 6;

fn forte_familia() -> FontFamily {
    FontFamily::Name("forte".into())
}

fn display_familia() -> FontFamily {
    FontFamily::Name("display".into())
}

/// Big Shoulders Display Black, uppercase with slightly open tracking: panel words, buttons, headings.
pub fn titulo(texto: impl AsRef<str>, tam: f32) -> RichText {
    RichText::new(texto.as_ref().to_uppercase())
        .family(display_familia())
        .size(tam)
        .extra_letter_spacing(tam * 0.04)
        .color(CREME)
}

/// The code as a block: monospace may break anywhere, so lines run full width.
pub fn job_codigo(codigo: &str, tam: f32, largura: f32) -> LayoutJob {
    let formato = TextFormat { font_id: FontId::new(tam, FontFamily::Monospace), color: CREME, ..Default::default() };
    let mut job = LayoutJob::single_section(codigo.into(), formato);
    job.wrap.max_width = largura;
    job.wrap.break_anywhere = true;
    job
}

/// The code's size: `maximo`, or just small enough to drop a last line shorter than a quarter of the width.
pub fn tam_codigo(ui: &Ui, codigo: &str, largura: f32, maximo: f32) -> f32 {
    let avanco = |tam: f32| ui.fonts_mut(|f| f.glyph_width(&FontId::monospace(tam), '0'));
    let por_linha = |tam: f32| ((largura / avanco(tam)) as usize).max(1);
    let letras = codigo.chars().count();
    let n = por_linha(maximo);
    let linhas = letras.div_ceil(n);
    if linhas < 2 || (letras - (linhas - 1) * n) as f32 * avanco(maximo) >= largura / 4.0 {
        return maximo;
    }
    let alvo = letras.div_ceil(linhas - 1);
    let mut tam = maximo;
    while por_linha(tam) < alvo {
        tam -= 0.25;
    }
    tam
}

/// The fonts the app ships with: its three faces, Hack, and monochrome emoji last in every family.
fn fontes_embutidas() -> FontDefinitions {
    let mut f = FontDefinitions::empty();
    for (nome, bytes) in [
        ("inter", &include_bytes!("../assets/fonts/Inter-Regular.ttf")[..]),
        ("inter-forte", &include_bytes!("../assets/fonts/Inter-SemiBold.ttf")[..]),
        ("display", &include_bytes!("../assets/fonts/BigShouldersDisplay-Black.ttf")[..]),
        // eframe is built without `default_fonts`, so Hack comes straight from its font crate.
        ("hack", epaint_default_fonts::HACK_REGULAR),
        ("emoji", epaint_default_fonts::NOTO_EMOJI_REGULAR),
    ] {
        f.font_data.insert(nome.into(), Arc::new(FontData::from_static(bytes)));
    }
    for (familia, nome) in [
        (FontFamily::Proportional, "inter"),
        (FontFamily::Monospace, "hack"),
        (forte_familia(), "inter-forte"),
        (display_familia(), "display"),
    ] {
        f.families.insert(familia, vec![nome.into(), "emoji".into()]);
    }
    f
}

pub fn aplicar_tema(ctx: &egui::Context) {
    ctx.set_fonts(fontes_embutidas());
    // Window and program names bring other scripts.
    fontes_do_sistema(ctx);

    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::new(14.0, forte_familia())),
            (TextStyle::Heading, FontId::new(20.0, display_familia())),
            (TextStyle::Monospace, FontId::monospace(14.0)),
        ]
        .into();
        s.spacing.item_spacing = vec2(MODULO, MODULO);
        s.spacing.interact_size = vec2(40.0, 40.0);
        s.spacing.button_padding = vec2(2.0 * MODULO, 0.0);
        s.spacing.combo_height = 320.0;
        let v = &mut s.visuals;
        v.dark_mode = true;
        v.override_text_color = Some(CREME);
        v.panel_fill = NOITE;
        v.window_fill = NOITE;
        v.extreme_bg_color = NOITE;
        v.faint_bg_color = NOITE;
        v.window_stroke = Stroke::new(1.0, CREME_SUAVE);
        v.window_corner_radius = CornerRadius::same(RAIO);
        v.menu_corner_radius = CornerRadius::same(RAIO);
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.selection.bg_fill = SANGUE;
        v.selection.stroke = Stroke::new(2.0, CREME);
        v.hyperlink_color = CREME;
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = NOITE;
        w.noninteractive.weak_bg_fill = NOITE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, LINHA);
        w.noninteractive.fg_stroke = Stroke::new(1.0, CREME);
        for (x, borda, fundo) in [
            (&mut w.inactive, CREME_SUAVE, NOITE),
            (&mut w.hovered, CREME, LINHA),
            (&mut w.active, CREME, LINHA),
            (&mut w.open, CREME_SUAVE, NOITE),
        ] {
            x.bg_fill = fundo;
            x.weak_bg_fill = fundo;
            x.bg_stroke = Stroke::new(1.0, borda);
            x.fg_stroke = Stroke::new(1.0, CREME);
            x.corner_radius = CornerRadius::same(RAIO);
            x.expansion = 0.0;
        }
        w.noninteractive.corner_radius = CornerRadius::same(RAIO);
    });
}

/// A font found on the system, for all four families, so each one is asked for only once.
fn fonte_do_arquivo(arquivo: &str, indice: u32) -> Option<FontInsert> {
    // Loaded and leaked once: egui keeps every installed face for the life of the app.
    type Lidos = HashMap<String, Option<&'static [u8]>>;
    static LIDOS: LazyLock<Mutex<Lidos>> = LazyLock::new(Default::default);
    let bytes = (*LIDOS
        .lock()
        .ok()?
        .entry(arquivo.to_owned())
        .or_insert_with(|| mapear(arquivo)))?;
    let mut dados = FontData::from_static(bytes);
    dados.index = indice;
    let familias = [FontFamily::Proportional, FontFamily::Monospace, forte_familia(), display_familia()]
        .into_iter()
        .map(|family| InsertFontFamily { family, priority: FontPriority::Lowest })
        .collect();
    Some(FontInsert::new(&format!("{arquivo}#{indice}"), dados, familias))
}

/// The file as memory that is never released. A system font is mapped, so only the pages the glyphs need
/// are loaded; one of the person's own is read whole, as copying over it in place would kill the app (SIGBUS).
fn mapear(arquivo: &str) -> Option<&'static [u8]> {
    // Windows only asks for files of its own fonts folder.
    if !cfg!(windows) && !arquivo.starts_with("/usr/") {
        return std::fs::read(arquivo).ok().map(|b| &*b.leak());
    }
    let f = std::fs::File::open(arquivo).ok()?;
    // SAFETY: a system font, which an update replaces with a new file instead of rewriting this one.
    let mapa = unsafe { memmap2::Mmap::map(&f) }.ok()?;
    Some(Box::leak(Box::new(mapa)))
}

/// One provider per file, asked in this order: egui drops a font without the glyph and tries the next.
#[cfg(windows)]
fn fontes_do_sistema(ctx: &egui::Context) {
    let pasta = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    // shortcut: a character none of these has keeps all of them mapped (~60 MB of file-backed pages), ask DirectWrite if that shows.
    for nome in ["msyh.ttc", "YuGothM.ttc", "msgothic.ttc", "malgun.ttf", "seguisym.ttf", "segoeui.ttf"] {
        let arquivo = format!(r"{pasta}\Fonts\{nome}");
        ctx.add_font_provider(Arc::new(move |_: &FallbackRequest<'_>| fonte_do_arquivo(&arquivo, 0)));
    }
}

#[cfg(not(windows))]
fn fontes_do_sistema(ctx: &egui::Context) {
    let tarde = ctx.clone();
    ctx.add_font_provider(Arc::new(move |pedido: &FallbackRequest<'_>| perguntar_fc(&tarde, pedido.cluster.chars().next()?)));
}

/// Waits `prazo` at most for `busca`, which runs on another thread. The outer `None` of `busca` is a failed search.
/// egui remembers a missing glyph for as long as its fonts live, so a late font goes in through `add_font`, which rebuilds them.
#[cfg(not(windows))]
fn com_prazo(
    ctx: &egui::Context,
    falhas: &'static std::sync::atomic::AtomicU8,
    prazo: Duration,
    busca: impl FnOnce() -> Option<Option<FontInsert>> + Send + 'static,
) -> Option<Option<FontInsert>> {
    use std::sync::atomic::Ordering::Relaxed;
    if falhas.load(Relaxed) >= 3 {
        return None;
    }
    // A rendezvous: `send` fails exactly when the answer is too late for anyone to take.
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        // A late answer still proves the search works: the failures counted for its delay are taken back.
        if let Err(std::sync::mpsc::SendError(Some(achada))) = tx.send(busca()) {
            falhas.store(0, Relaxed);
            if let Some(fonte) = achada {
                ctx.add_font(fonte);
                ctx.request_repaint();
            }
        }
    });
    let resposta = rx.recv_timeout(prazo).ok().flatten();
    if resposta.is_none() {
        falhas.fetch_add(1, Relaxed);
    }
    resposta
}

/// Which installed font has `c`, according to fontconfig. It runs on the UI thread, so it is bounded:
/// after three failures a missing or stuck `fc-list` is not asked again (one slow answer is a cold cache).
#[cfg(not(windows))]
fn perguntar_fc(ctx: &egui::Context, c: char) -> Option<FontInsert> {
    type Vistos = HashMap<char, Option<(String, u32)>>;
    static VISTOS: LazyLock<Mutex<Vistos>> = LazyLock::new(Default::default);
    static FALHAS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let visto = VISTOS.lock().ok()?.get(&c).cloned();
    if let Some(v) = visto {
        let (arquivo, indice) = v?;
        return fonte_do_arquivo(&arquivo, indice);
    }
    com_prazo(ctx, &FALHAS, Duration::from_millis(200), move || {
        let saida = std::process::Command::new("fc-list")
            // Outline fonts only: egui cannot draw bitmap colour fonts.
            .arg(format!(":charset={:x}:outline=true", c as u32))
            .args(["-f", "%{index}\t%{style[0]}\t%{file}\n"])
            .output()
            .ok()?;
        let achada = melhor_fonte(&String::from_utf8_lossy(&saida.stdout)).map(|(a, i)| (a.to_owned(), i));
        VISTOS.lock().ok()?.insert(c, achada.clone());
        Some(achada.and_then(|(arquivo, indice)| fonte_do_arquivo(&arquivo, indice)))
    })?
}

/// Best line of `fc-list -f "%{index}\t%{style[0]}\t%{file}\n"`: a regular weight first, then sans, not mono.
/// Named instances of a variable font (index above 16 bits) are skipped.
#[cfg(any(not(windows), test))]
fn melhor_fonte(saida: &str) -> Option<(&str, u32)> {
    saida
        .lines()
        .filter_map(|linha| {
            let mut campos = linha.splitn(3, '\t');
            let indice: u32 = campos.next()?.parse().ok()?;
            let (estilo, arquivo) = (campos.next()?, campos.next()?);
            (indice <= 0xffff).then_some((estilo, arquivo, indice))
        })
        .min_by_key(|&(estilo, arquivo, indice)| {
            let nome = arquivo.rsplit('/').next().unwrap_or(arquivo);
            (!matches!(estilo, "Regular" | "Book"), !nome.contains("Sans"), nome.contains("Mono"), arquivo, indice)
        })
        .map(|(_, arquivo, indice)| (arquivo, indice))
}

/// A click that is not the tail of a double click or of a held key: the second one never reaches
/// the button that replaced the first one.
pub fn clicou(r: &Response) -> bool {
    let segurada = || {
        r.ctx.input(|i| {
            i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Enter | egui::Key::Space, pressed: true, repeat: true, .. }))
        })
    };
    r.clicked() && !r.double_clicked() && !r.triple_clicked() && (r.clicked_by(egui::PointerButton::Primary) || !segurada())
}

/// A double click whose first click was on this widget too: a button that vanished under the mouse
/// must not hand its second click to what took its place.
pub fn duplo_clique(ui: &Ui, r: &Response) -> bool {
    if !r.clicked() {
        return false;
    }
    let id = r.id.with("clique");
    let agora = ui.input(|i| i.time);
    let antes = ui.data(|d| d.get_temp::<f64>(id));
    ui.data_mut(|d| d.insert_temp(id, agora));
    let prazo = ui.ctx().options(|o| o.input_options.max_double_click_delay);
    r.double_clicked() && antes.is_some_and(|t| agora - t < prazo)
}

/// Selects the whole text when the field takes the focus, so a paste replaces it; a selection the
/// person dragged stays.
/// Waits for the button to be up: the press that focused the field also places the cursor.
pub fn selecionar_ao_focar(ui: &Ui, r: &Response, texto: &str) {
    calar_selecao_do_app(ui, r.id, texto);
    let pendente = r.id.with("selecionar");
    if r.gained_focus() {
        ui.data_mut(|d| d.insert_temp(pendente, true));
    }
    if ui.data(|d| d.get_temp::<bool>(pendente)) != Some(true) || ui.input(|i| i.pointer.any_down()) {
        return;
    }
    ui.data_mut(|d| d.remove::<bool>(pendente));
    selecionar_tudo(ui.ctx(), r.id, texto);
}

/// Selects all of a field's text, unless something is already selected.
fn selecionar_tudo(ctx: &egui::Context, id: egui::Id, texto: &str) {
    if let Some(mut estado) = egui::TextEdit::load_state(ctx, id)
        && estado.cursor.char_range().is_none_or(|s| s.is_empty())
    {
        let tudo = CCursorRange::two(CCursor::default(), CCursor::new(texto.chars().count()));
        estado.cursor.set_char_range(Some(tudo));
        estado.store(ctx, id);
        // Read first: `data_mut` holds the lock this would take again.
        let passe = ctx.cumulative_pass_nr();
        ctx.data_mut(|d| d.insert_temp(id.with(SELECAO_DO_APP), passe));
    }
}

/// Marks a field with the pass in which the app selected its text.
const SELECAO_DO_APP: &str = "selecao_do_app";

/// The app's own "select all" must not reach the primary selection, where a middle click would paste the old code.
/// egui reports a selection on the first later pass with the pointer up.
fn calar_selecao_do_app(ui: &Ui, id: egui::Id, texto: &str) {
    let marca = id.with(SELECAO_DO_APP);
    let passe = ui.ctx().cumulative_pass_nr();
    if ui.data(|d| d.get_temp::<u64>(marca)).is_none_or(|p| p >= passe) || ui.input(|i| i.pointer.any_down()) {
        return;
    }
    ui.data_mut(|d| d.remove::<u64>(marca));
    ui.ctx().output_mut(|o| o.commands.retain(|c| !matches!(c, egui::OutputCommand::TextSelectionSettled(s) if s == texto)));
}

/// The label never wraps: at the end of a wrapped row the whole button moves to the next one.
fn botao(ui: &mut Ui, texto: RichText) -> Response {
    ui.add(egui::Button::new(texto).wrap_mode(egui::TextWrapMode::Extend))
}

/// Solid red action, cream display label, cream 2 px border on hover.
pub fn primario(ui: &mut Ui, texto: &str) -> Response {
    ui.scope(|ui| {
        // egui draws a disabled button as `inactive`: it keeps a readable CREME label on a darker red.
        let parado = if ui.is_enabled() { VERMELHO } else { SANGUE };
        let v = &mut ui.visuals_mut().widgets;
        for (x, fundo, borda) in [
            (&mut v.inactive, parado, Stroke::new(1.0, parado)),
            (&mut v.hovered, VERMELHO, Stroke::new(2.0, CREME)),
            (&mut v.active, SANGUE, Stroke::new(2.0, CREME)),
        ] {
            x.weak_bg_fill = fundo;
            x.bg_fill = fundo;
            x.bg_stroke = borda;
        }
        botao(ui, titulo(texto, 18.0))
    })
    .inner
}

/// 1 px cream outline action.
pub fn secundario(ui: &mut Ui, texto: &str) -> Response {
    secundario_tam(ui, texto, 18.0)
}

/// `secundario` with a chosen label size, for the narrow watching strip.
pub fn secundario_tam(ui: &mut Ui, texto: &str, tam: f32) -> Response {
    ui.scope(|ui| {
        let (borda, cor) = if ui.is_enabled() { (CREME, CREME) } else { (LINHA, CREME_SUAVE) };
        let v = &mut ui.visuals_mut().widgets;
        for x in [&mut v.inactive, &mut v.open] {
            x.bg_stroke = Stroke::new(1.0, borda);
        }
        botao(ui, titulo(texto, tam).color(cor))
    })
    .inner
}

/// Room that buttons with these labels take at the end of a row, each with the spacing before it.
/// With it the row is laid out left to right, so Tab and screen readers follow what is on screen.
pub fn largura_botoes(ui: &Ui, textos: &[&str], tam: f32) -> f32 {
    let s = ui.spacing();
    textos
        .iter()
        .map(|&t| {
            let texto = egui::WidgetText::from(titulo(t, tam));
            let g = texto.into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, TextStyle::Button);
            g.size().x + 2.0 * s.button_padding.x + s.item_spacing.x
        })
        .sum()
}

/// The part of a row before its buttons: all the width but `reservado`, laid out left to right.
pub fn antes_dos_botoes(ui: &mut Ui, reservado: f32, altura: f32, conteudo: impl FnOnce(&mut Ui)) {
    let largura = (ui.available_width() - reservado).max(0.0);
    ui.allocate_ui_with_layout(vec2(largura, altura), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(largura);
        conteudo(ui);
    });
}

/// Controls that stay visible but inert while a stream runs: softer text and a full-alpha border,
/// not the faded grey of `disable()`.
pub fn travados(ui: &mut Ui, travar: bool, conteudo: impl FnOnce(&mut Ui)) {
    ui.scope(|ui| {
        if travar {
            let v = ui.visuals_mut();
            v.disabled_alpha = 1.0;
            v.override_text_color = Some(CREME_SUAVE);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINHA);
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, CREME_SUAVE);
            // The disabled selects and fields are painted with `inactive`: border and arrow.
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINHA);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, CREME_SUAVE);
        }
        ui.add_enabled_ui(!travar, conteudo);
    });
}

/// Width `volume` takes in the watching strip: label, bar and the percentage.
pub const LARG_VOLUME: f32 = 200.0;

/// Volume bar, 0 to 100 %. The theme fills controls with the strip's own colour, so the rail needs its own,
/// and both rail and fill keep 3:1 on NOITE.
pub fn volume(ui: &mut Ui, pct: &mut u8) -> Response {
    ui.allocate_ui_with_layout(egui::vec2(LARG_VOLUME, 24.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = MODULO;
        ui.spacing_mut().button_padding.x = 4.0;
        // The box fits "100%" whatever it shows, so it never moves.
        let cem = egui::WidgetText::from("100%").into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, TextStyle::Button);
        let caixa = (cem.size().x + 2.0 * ui.spacing().button_padding.x).ceil();
        ui.spacing_mut().interact_size.x = caixa;
        let v = ui.visuals_mut();
        v.widgets.inactive.bg_fill = CREME_SUAVE;
        v.selection.bg_fill = VERMELHO_VIVO;
        let nome = ui.label(RichText::new("Volume").size(12.0)).id;
        // The bar takes what is left, so the box ends at the right edge.
        ui.spacing_mut().slider_width = ui.available_width() - caixa - MODULO;
        ui.add(egui::Slider::new(pct, 0..=100).suffix("%").trailing_fill(true)).labelled_by(nome)
    })
    .inner
}

/// Inside an open combo: long names truncate at the combo's width.
pub fn itens_truncados(ui: &mut Ui, largura: f32) {
    // The list's own margin and border count, so it opens as wide as the field.
    let margem = Frame::popup(ui.style()).total_margin().sum().x;
    ui.set_max_width(largura - margem);
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

/// Small label above a control.
pub fn rotulo(ui: &mut Ui, texto: &str) -> Response {
    ui.label(RichText::new(texto).size(12.0).family(forte_familia()))
}

/// The focus ring shows after Tab/arrow navigation and hides at the next pointer press.
fn modo_teclado(antes: bool, tecla: bool, ponteiro: bool) -> bool {
    !ponteiro && (antes || tecla)
}

/// Keyboard-only focus ring for every focusable widget (tabs, buttons, combos): cream 2 px.
/// Egui's own focus look is just the `active` fill, too faint on its own. Call once per frame.
pub fn anel_foco(ctx: &egui::Context) {
    if !em_modo_teclado(ctx) {
        return;
    }
    // A click keeps the focus; the ring is for the keyboard only.
    if let Some(r) = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)) {
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("anel_foco")));
        p.rect_stroke(r.rect, CornerRadius::same(RAIO), Stroke::new(2.0, CREME), egui::StrokeKind::Inside);
    }
}

fn em_modo_teclado(ctx: &egui::Context) -> bool {
    let (tecla, ponteiro) = ctx.input(|i| {
        let tecla = [egui::Key::Tab, egui::Key::ArrowLeft, egui::Key::ArrowRight, egui::Key::ArrowUp, egui::Key::ArrowDown]
            .into_iter()
            .any(|k| i.key_pressed(k));
        (tecla, i.pointer.any_pressed())
    });
    let id_teclado = egui::Id::unique("mkv-teclado");
    ctx.data_mut(|d| {
        let v = d.get_temp_mut_or_default::<bool>(id_teclado);
        *v = modo_teclado(*v, tecla, ponteiro);
        *v
    })
}

/// Call at the end of a scroll area's content: egui does not scroll to what Tab focuses.
/// Once per focus change, so the wheel stays free afterwards.
pub fn seguir_foco(ui: &mut Ui) {
    let teclado = em_modo_teclado(ui.ctx());
    let foco = ui.memory(|m| m.focused());
    let id = ui.scope_id().with("foco");
    if ui.data(|d| d.get_temp::<Option<egui::Id>>(id)) == Some(foco) {
        return;
    }
    ui.data_mut(|d| d.insert_temp(id, foco));
    let Some(r) = foco.and_then(|f| ui.ctx().read_response(f)) else { return };
    // Neither a menu item nor a header control, which is in view but outside this area.
    let de_fora = r.layer_id != ui.layer_id() || (r.interact_rect.is_positive() && !ui.clip_rect().contains_rect(r.interact_rect));
    if teclado && !de_fora {
        ui.scroll_to_rect(r.rect.expand(MODULO), None);
    }
}

/// Underlined tab.
pub fn aba(ui: &mut Ui, ativa: bool, texto: &str) -> Response {
    let cor = if ativa { CREME } else { CREME_SUAVE };
    let fonte = FontId::new(18.0, display_familia());
    let g = ui.painter().layout_no_wrap(texto.to_uppercase(), fonte, cor);
    let (rect, r) = ui.allocate_exact_size(vec2(g.size().x + 4.0 * MODULO, 6.0 * MODULO - 1.0), Sense::click());
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, ativa, texto));
    // egui reports a selected widget as toggled; a tab is selected.
    ui.ctx().accesskit_node_builder(r.id, |n| {
        n.set_selected(ativa);
        n.clear_toggled();
    });
    let cor = if r.hovered() { CREME } else { cor };
    let p = ui.painter();
    p.galley(rect.center() - g.size() / 2.0, g, cor);
    if ativa {
        p.hline(rect.x_range(), rect.bottom() - 1.0, Stroke::new(2.0, VERMELHO_VIVO));
    }
    r
}

/// The panel: PAINEL fill, 1 px LINHA frame, no decoration of its own (the sky scene is `ceu`).
pub fn painel<R>(ui: &mut Ui, conteudo: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(PAINEL)
        .stroke(Stroke::new(1.0, LINHA))
        .corner_radius(CornerRadius::same(RAIO))
        .inner_margin(Margin::same(2 * MODULO as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            conteudo(ui)
        })
        .inner
}

/// Marks a label as a live region, so a screen reader announces it when it changes.
pub fn vivo(ui: &Ui, r: &Response, modo: egui::accesskit::Live) {
    ui.ctx().accesskit_node_builder(r.id, |n| n.set_live(modo));
}

/// Label size of the watching strip's buttons: smaller in a narrow one.
pub fn tam_faixa(largura: f32) -> f32 {
    if largura < 720.0 { 14.0 } else { 18.0 }
}

/// A row about the own broadcast in the watching strip: what it says on the left, on the right the buttons named in
/// `rotulos`, drawn by `botoes` at the size it is given.
fn linha_da_faixa(ui: &mut Ui, texto: &str, altura: f32, rotulos: &[&str], botoes: impl FnOnce(&mut Ui, f32)) {
    let tam = tam_faixa(ui.available_width());
    let reservado = largura_botoes(ui, rotulos, tam);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), altura), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        antes_dos_botoes(ui, reservado, altura, |ui| {
            let r = ui.add(egui::Label::new(texto).wrap());
            vivo(ui, &r, egui::accesskit::Live::Polite);
        });
        botoes(ui, tam);
    });
}

/// On air: copy and stop. Returns `(copiar, parar)`. `altura` is the measured height of `texto`, at least 24.
pub fn linha_transmitindo(ui: &mut Ui, texto: &str, altura: f32, copiado: bool) -> (bool, bool) {
    let (mut copiar, mut parar) = (false, false);
    let rotulo = if copiado { "Copiado" } else { "Copiar" };
    linha_da_faixa(ui, texto, altura, &[rotulo, "Parar transmissão"], |ui, tam| {
        copiar = secundario_tam(ui, rotulo, tam).clicked();
        parar = clicou(&secundario_tam(ui, "Parar transmissão", tam));
    });
    (copiar, parar)
}

/// A text with one button: why the broadcast is off the air ("Entendi") or the update notice. Returns true when
/// it was pressed.
pub fn linha_com_botao(ui: &mut Ui, texto: &str, altura: f32, rotulo: &str) -> bool {
    let mut apertado = false;
    linha_da_faixa(ui, texto, altura, &[rotulo], |ui, tam| apertado = clicou(&secundario_tam(ui, rotulo, tam)));
    apertado
}

/// Held alert: 2 px cream border, the word "Alerta" and the dismiss action. Returns true when "Entendi" was pressed.
pub fn alerta(ui: &mut Ui, mensagem: &str) -> bool {
    let mut visto = false;
    // 24 px from the panel above (8 px item spacing + 16 px).
    ui.add_space(2.0 * MODULO);
    let quadro = Frame::new()
        .fill(NOITE)
        .stroke(Stroke::new(2.0, CREME))
        .corner_radius(CornerRadius::same(RAIO))
        .inner_margin(Margin::symmetric(2 * MODULO as i8, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let reservado = largura_botoes(ui, &["Entendi"], 18.0);
            // The button stays at the right, centred on however tall the message gets.
            ui.horizontal(|ui| {
                antes_dos_botoes(ui, reservado, 40.0, |ui| {
                    ui.vertical(|ui| {
                        ui.label(titulo("Alerta", 18.0));
                        let r = ui.add(egui::Label::new(mensagem).wrap());
                        vivo(ui, &r, egui::accesskit::Live::Assertive);
                    });
                });
                visto = secundario(ui, "Entendi").clicked();
            });
        });
    // A new message scrolls into view once; one that was not on screen in the last pass is new again.
    let id = egui::Id::unique("alerta-rolado");
    let agora = ui.ctx().cumulative_pass_nr();
    let ja = ui.data(|d| d.get_temp::<(String, u64)>(id)).is_some_and(|(m, passo)| m == mensagem && passo + 1 >= agora);
    if !ja {
        quadro.response.scroll_to_me(None);
    }
    ui.data_mut(|d| {
        if visto {
            d.remove::<(String, u64)>(id);
        } else {
            d.insert_temp(id, (mensagem.to_owned(), agora));
        }
    });
    visto
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ceu {
    Pronto,
    Conectando,
    AoVivo,
}

/// (sky, bat) for a state.
pub fn cores_ceu(c: Ceu) -> (Color32, Color32) {
    match c {
        Ceu::Pronto => (Color32::from_rgb(0x1c, 0x0d, 0x0e), LINHA),
        Ceu::Conectando => (Color32::from_rgb(0x3d, 0x12, 0x14), SILHUETA),
        Ceu::AoVivo => (SANGUE, SILHUETA),
    }
}

/// Skyline edge in Pronto: CREME_SUAVE at 0.6 alpha.
fn perfil_pronto() -> Color32 {
    CREME_SUAVE.gamma_multiply(0.6)
}

/// WCAG contrast ratio, 1.0 to 21.0.
#[cfg(test)]
pub fn contraste(a: Color32, b: Color32) -> f32 {
    fn lum(c: Color32) -> f32 {
        let f = |v: u8| {
            let s = v as f32 / 255.0;
            if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
    }
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The white bat silhouette, decoded and uploaded once per context.
fn textura(ctx: &egui::Context) -> TextureHandle {
    let id = egui::Id::unique("morcego");
    if let Some(t) = ctx.data(|d| d.get_temp::<TextureHandle>(id)) {
        return t;
    }
    let i = eframe::icon_data::from_png_bytes(include_bytes!("../assets/morcego.png")).expect("morcego embutido");
    let img = egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.rgba);
    let t = ctx.load_texture("morcego", img, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, t.clone()));
    t
}

fn pinta_morcego(ui: &Ui, rect: Rect, cor: Color32) {
    let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    ui.painter().image(textura(ui.ctx()).id(), rect, uv, cor);
}

/// Small tinted bat (2:1) for the watching strip.
pub fn morcego(ui: &mut Ui, largura: f32, cor: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(largura, largura / 2.0), Sense::hover());
    pinta_morcego(ui, rect, cor);
}

/// Top of a skyline building: flat, pointed roof, spire, or a narrower stepped block (heights as sky fractions).
#[derive(Clone, Copy)]
enum Topo {
    Plano,
    Telhado(f32),
    Torre(f32),
    Degrau(f32),
}

/// Sky scene: sky, a convex-piece skyline along the bottom, the tinted bat, then the state word.
pub fn ceu(ui: &mut Ui, estado: Ceu, palavra: &str, altura: f32) {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), altura), Sense::hover());
    // The word is painted, not a label, so name it for screen readers.
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, palavra));
    vivo(ui, &r, egui::accesskit::Live::Polite);
    let p = ui.painter_at(rect);
    let (fundo, cor_morcego) = cores_ceu(estado);
    p.rect_filled(rect, CornerRadius::same(RAIO), fundo);

    let bw = (rect.width() * 0.25).clamp(80.0, 150.0);
    let b = Rect::from_min_size(egui::pos2(rect.right() - bw - 3.0 * MODULO, rect.top() + MODULO), vec2(bw, bw / 2.0));
    pinta_morcego(ui, b, cor_morcego);

    // (width, height, top) as fractions of the scene; widths sum to 1. Tall towers sit between the word
    // (left, below 0.40) and the bat (right, below 0.30). Every piece is a rect or a triangle, so all convex.
    use Topo::{Degrau, Plano, Telhado, Torre};
    const PREDIOS: [(f32, f32, Topo); 19] = [
        (0.06, 0.16, Plano), (0.05, 0.26, Torre(0.09)), (0.06, 0.20, Plano), (0.05, 0.30, Telhado(0.08)),
        (0.07, 0.18, Plano), (0.05, 0.27, Degrau(0.07)), (0.05, 0.20, Plano), (0.05, 0.15, Plano),
        (0.06, 0.38, Degrau(0.08)), (0.05, 0.44, Torre(0.11)), (0.06, 0.34, Plano), (0.04, 0.45, Torre(0.10)),
        (0.03, 0.28, Plano), (0.06, 0.22, Plano), (0.05, 0.27, Telhado(0.03)), (0.07, 0.17, Plano),
        (0.05, 0.26, Degrau(0.04)), (0.05, 0.19, Plano), (0.04, 0.15, Plano),
    ];
    // In Pronto the skyline is ~1.1:1 against the sky, so its edge is drawn lighter there.
    let linha = Stroke::new(1.0, if estado == Ceu::Pronto { perfil_pronto() } else { LINHA });
    let mut x = rect.left();
    for (i, (w, h, topo)) in PREDIOS.iter().enumerate() {
        let (w, h) = (w * rect.width(), h * altura);
        let canto = |sw, se| CornerRadius { nw: 0, ne: 0, sw, se };
        let raio = canto(if i == 0 { RAIO } else { 0 }, if i == PREDIOS.len() - 1 { RAIO } else { 0 });
        let r = Rect::from_min_max(egui::pos2(x, rect.bottom() - h), egui::pos2(x + w, rect.bottom()));
        p.rect_filled(r, raio, SILHUETA);
        let (c, y) = (r.center().x, r.top());
        // Top edge, drawn as a 1 px LINHA outline so the skyline reads against the darkest sky.
        let perfil = match *topo {
            Plano => vec![egui::pos2(r.left(), y), egui::pos2(r.right(), y)],
            Telhado(t) => vec![egui::pos2(r.left(), y), egui::pos2(c, y - t * altura), egui::pos2(r.right(), y)],
            Torre(t) => {
                let (l, d) = (c - 0.15 * w, c + 0.15 * w);
                p.add(Shape::convex_polygon(vec![egui::pos2(l, y), egui::pos2(c, y - t * altura), egui::pos2(d, y)], SILHUETA, Stroke::NONE));
                vec![egui::pos2(r.left(), y), egui::pos2(l, y), egui::pos2(c, y - t * altura), egui::pos2(d, y), egui::pos2(r.right(), y)]
            }
            Degrau(t) => {
                let (l, d, y2) = (c - 0.3 * w, c + 0.3 * w, y - t * altura);
                p.rect_filled(Rect::from_min_max(egui::pos2(l, y2), egui::pos2(d, y)), 0.0, SILHUETA);
                vec![egui::pos2(r.left(), y), egui::pos2(l, y), egui::pos2(l, y2), egui::pos2(d, y2), egui::pos2(d, y), egui::pos2(r.right(), y)]
            }
        };
        if let Topo::Telhado(t) = topo {
            p.add(Shape::convex_polygon(vec![egui::pos2(r.left(), y), egui::pos2(c, y - t * altura), egui::pos2(r.right(), y)], SILHUETA, Stroke::NONE));
        }
        p.add(Shape::line(perfil, linha));
        x += w;
    }

    let mut job = LayoutJob::default();
    let tam = 40.0;
    job.append(
        &palavra.to_uppercase(),
        0.0,
        TextFormat {
            font_id: FontId::new(tam, display_familia()),
            color: CREME,
            extra_letter_spacing: tam * 0.04,
            ..Default::default()
        },
    );
    let g = p.layout_job(job);
    p.galley(egui::pos2(rect.left() + 2.0 * MODULO, rect.top() + 2.0 * MODULO), g, CREME);
}

/// Elapsed on-air time as the sign shows it.
pub fn tempo_ao_vivo(d: Duration) -> String {
    let min = d.as_secs() / 60;
    match min {
        0 => "agora".into(),
        1..=59 => format!("há {min} min"),
        _ => format!("há {} h {:02} min", min / 60, min % 60),
    }
}

/// Under the sign: time on air, who is watching and, from two on, what that costs in upload
/// (each viewer gets their own copy, at most the top rung's rate).
pub fn texto_no_ar(d: Duration, assistindo: usize, kbps_topo: u64) -> String {
    let mut t = format!("{}, {assistindo} assistindo", tempo_ao_vivo(d));
    if assistindo >= 2 {
        t.push_str(&format!(" (até {} Mbps de upload)", (assistindo as u64 * kbps_topo).div_ceil(1000)));
    }
    t
}

/// Strip text: what is on screen and, when a pinned quality was not honoured, why.
pub fn texto_rendicao(escolhida: Option<&str>, atual: Option<&str>, rendicoes: &[String]) -> String {
    match (escolhida, atual) {
        (_, None) => "Aguardando vídeo".into(),
        // The new decoder takes over after the old one stops, so a pinned rendition that exists is on its way.
        (Some(e), Some(a)) if e != a && rendicoes.iter().any(|r| r == e) => format!("Exibindo {a}, trocando para {e}"),
        (Some(e), Some(a)) if e != a => format!("Exibindo {a}: {e} não está disponível"),
        (_, Some(a)) => format!("Exibindo {a}"),
    }
}

/// Strip text for a direct path. A zero `rtt` means the link has not measured one, so no ping is shown.
pub fn texto_conexao(rtt: Duration) -> String {
    if rtt.is_zero() {
        "Direto".into()
    } else {
        format!("Direto, ping {} ms", (rtt.as_secs_f64() * 1000.0).round() as u64)
    }
}

/// Strip text for a picture that stopped changing; nothing before 3 s, so a hiccup is not announced.
pub fn texto_sem_imagem(d: Duration) -> Option<String> {
    (d >= Duration::from_secs(3)).then(|| format!("Sem imagem há {} s", d.as_secs()))
}

/// SemiBold body-size font for the freeze notice.
pub fn fonte_aviso(ui: &Ui) -> FontId {
    FontId::new(egui::TextStyle::Body.resolve(ui.style()).size, forte_familia())
}

/// Freeze notice on its own line. Polite live region with a constant name, so a screen reader
/// announces it once per freeze and not on every tick of the seconds counter.
pub fn aviso_congelada(ui: &mut Ui, texto: &str) {
    let r = ui.label(RichText::new(texto).font(fonte_aviso(ui)).color(CREME));
    ui.ctx().accesskit_node_builder(r.id, |n| {
        // A `Label` is named by its value; a status keeps the fixed name.
        n.set_role(egui::accesskit::Role::Status);
        n.set_live(egui::accesskit::Live::Polite);
        n.set_label("Sem imagem");
        n.clear_value();
    });
}

/// The video being watched: `moq_ext_egui::VideoView` with one pass per frame.
pub struct Video {
    frames: VideoFrames,
    tela: FrameView,
    despertador: Despertador,
    /// Aborted when the view is dropped.
    _acorda: JoinSet<()>,
}

impl Video {
    pub fn novo(ctx: &egui::Context, frames: VideoFrames, render_state: Option<&RenderState>) -> Self {
        let (janela, mut proximos) = (ctx.clone(), frames.clone());
        let despertador = Despertador::default();
        let do_quadro = despertador.clone();
        let mut acorda = JoinSet::new();
        acorda.spawn(async move {
            while proximos.next().await.is_some() {
                do_quadro.quadro(&janela);
            }
        });
        Self { frames, tela: FrameView::new(ctx, "mkv-live", render_state), despertador, _acorda: acorda }
    }

    /// The newest frame.
    pub fn imagem(&mut self) -> egui::Image<'_> {
        // Before taking the frame, so one arriving during this pass still wakes the next.
        self.despertador.desenhou();
        if let Some(quadro) = self.frames.try_next() {
            self.tela.render_frame(&quadro);
        }
        self.tela.image()
    }
}

/// Wakes the window for a new frame only while the video is being drawn: on the other tab there is no
/// picture to show, and the form must not repaint at the frame rate.
#[derive(Clone, Default)]
struct Despertador(Arc<AtomicBool>);

impl Despertador {
    fn desenhou(&self) {
        self.0.store(true, SeqCst);
    }

    fn quadro(&self, ctx: &egui::Context) {
        if self.0.swap(false, SeqCst) {
            acordar(ctx);
        }
    }
}

/// A delayed request is painted once; `request_repaint` is painted twice.
fn acordar(ctx: &egui::Context) {
    ctx.request_repaint_after(Duration::from_nanos(1));
}

/// A paste with a whole code in it takes the focused field over, instead of landing in the middle of an old one.
pub fn colar_codigo(ui: &Ui, r: &Response, texto: &mut String) {
    if !r.has_focus() {
        return;
    }
    let colado = ui.input(|i| {
        i.events.iter().rev().find_map(|e| match e {
            egui::Event::Paste(colado) => parse_codigo(colado).ok(),
            _ => None,
        })
    });
    if let Some(codigo) = colado {
        *texto = codigo.to_string();
        // A middle click pastes where it clicks, and the cursor would stay there, inside the code.
        if let Some(mut estado) = egui::TextEdit::load_state(ui.ctx(), r.id) {
            estado.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(texto.chars().count()))));
            estado.store(ui.ctx(), r.id);
        }
        // The field was already drawn with the old text.
        ui.ctx().request_repaint();
    }
}

/// Right-click "Colar": the mouse has no other way to paste into a field. Replaces the text, unless part
/// of it is selected.
pub fn menu_colar(r: &Response, texto: &str) {
    r.context_menu(|ui| {
        if ui.button("Colar").clicked() {
            r.request_focus();
            selecionar_tudo(ui.ctx(), r.id, texto);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
    });
}

/// Tells when the stream has been on the relay for `TOLERANCIA_RELAY` in a row.
#[derive(Default)]
pub struct VigiaRelay {
    desde: Option<Instant>,
}

impl VigiaRelay {
    pub fn ver(&mut self, relay: Option<bool>, agora: Instant) -> bool {
        if relay != Some(true) {
            self.desde = None;
            return false;
        }
        agora.duration_since(*self.desde.get_or_insert(agora)) >= crate::assistir::TOLERANCIA_RELAY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_codigo_quebra_em_qualquer_ponto() {
        let j = job_codigo("ilv1:mkv-live-abc", 28.0, 300.0);
        assert!(j.wrap.break_anywhere);
        assert_eq!(j.wrap.max_width, 300.0);
        assert_eq!(j.text, "ilv1:mkv-live-abc");
    }

    #[test]
    fn tempo_ao_vivo_formata() {
        assert_eq!(tempo_ao_vivo(Duration::from_secs(20)), "agora");
        assert_eq!(tempo_ao_vivo(Duration::from_secs(90)), "há 1 min");
        assert_eq!(tempo_ao_vivo(Duration::from_secs(12 * 60)), "há 12 min");
        assert_eq!(tempo_ao_vivo(Duration::from_secs(3 * 3600 + 5 * 60)), "há 3 h 05 min");
    }

    #[test]
    fn texto_no_ar_soma_o_upload_a_partir_de_dois() {
        let d = Duration::from_secs(12 * 60);
        assert_eq!(texto_no_ar(d, 2, 10000), "há 12 min, 2 assistindo (até 20 Mbps de upload)");
        assert_eq!(texto_no_ar(d, 1, 10000), "há 12 min, 1 assistindo");
        assert_eq!(texto_no_ar(Duration::ZERO, 0, 10000), "agora, 0 assistindo");
        assert_eq!(texto_no_ar(d, 3, 6000), "há 12 min, 3 assistindo (até 18 Mbps de upload)");
    }

    /// The first `fc-list` of a busy machine can miss its deadline: that character must not stay a box.
    #[cfg(not(windows))]
    #[test]
    fn fonte_que_chega_atrasada_ainda_desenha() {
        let ctx = egui::Context::default();
        let mut fontes = fontes_embutidas();
        fontes.families.get_mut(&FontFamily::Proportional).unwrap().retain(|n| n != "emoji");
        ctx.set_fonts(fontes);
        let tarde = ctx.clone();
        ctx.add_font_provider(Arc::new(move |_: &FallbackRequest<'_>| {
            static FALHAS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
            com_prazo(&tarde, &FALHAS, Duration::from_millis(1), || {
                std::thread::sleep(Duration::from_millis(100));
                let dados = FontData::from_static(epaint_default_fonts::NOTO_EMOJI_REGULAR);
                let familia = InsertFontFamily { family: FontFamily::Proportional, priority: FontPriority::Lowest };
                Some(Some(FontInsert::new("atrasada", dados, vec![familia])))
            })?
        }));
        let desenha = || {
            let mut tem = false;
            let mut saida = ctx.run_ui(Default::default(), |ui| tem = ui.fonts_mut(|f| f.has_glyph(&FontId::proportional(14.0), '😀')));
            saida.textures_delta.clear();
            tem
        };
        assert!(!desenha(), "the search must miss its deadline");
        let fim = std::time::Instant::now() + Duration::from_secs(5);
        while !desenha() {
            assert!(std::time::Instant::now() < fim, "the late font never reached egui");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Slow is not broken: three late letters of one frame must not keep a fourth, not asked yet, a box forever.
    #[cfg(not(windows))]
    #[test]
    fn quarta_letra_aparece_depois_das_atrasadas() {
        static FALHAS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
        const TRES: [char; 3] = ['😀', '😁', '😂'];
        // Only the icon font has this one.
        const QUARTA: char = '\u{e600}';
        let ctx = egui::Context::default();
        let mut fontes = fontes_embutidas();
        fontes.families.get_mut(&FontFamily::Proportional).unwrap().retain(|n| n != "emoji");
        ctx.set_fonts(fontes);
        let tarde = ctx.clone();
        ctx.add_font_provider(Arc::new(move |pedido: &FallbackRequest<'_>| {
            let (nome, bytes) = match pedido.cluster.chars().next()? {
                QUARTA => ("icones", epaint_default_fonts::EMOJI_ICON),
                c if TRES.contains(&c) => ("emojis", epaint_default_fonts::NOTO_EMOJI_REGULAR),
                _ => return None,
            };
            com_prazo(&tarde, &FALHAS, Duration::from_millis(1), move || {
                std::thread::sleep(Duration::from_millis(100));
                let familia = InsertFontFamily { family: FontFamily::Proportional, priority: FontPriority::Lowest };
                Some(Some(FontInsert::new(nome, FontData::from_static(bytes), vec![familia])))
            })?
        }));
        let desenha = |letras: &[char]| {
            let mut tem = true;
            let mut saida = ctx.run_ui(Default::default(), |ui| {
                ui.fonts_mut(|f| letras.iter().for_each(|&c| tem &= f.has_glyph(&FontId::proportional(14.0), c)))
            });
            saida.textures_delta.clear();
            tem
        };
        assert!(!desenha(&[TRES[0], TRES[1], TRES[2], QUARTA]));
        let fim = std::time::Instant::now() + Duration::from_secs(5);
        while !desenha(&[QUARTA]) {
            assert!(std::time::Instant::now() < fim, "the fourth letter was never asked for again");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn melhor_fonte_prefere_sans_regular() {
        let saida = "0\tBold\t/f/NotoSansCJK-Bold.ttc\n0\tRegular\t/f/NotoSerifCJK-Regular.ttc\n2\tRegular\t/f/NotoSansCJK-Regular.ttc\n\
                     0\tRegular\t/f/NotoSansCJK-Regular.ttc\n65536\tRegular\t/f/NotoSansCJK-VF.ttc\n";
        assert_eq!(melhor_fonte(saida), Some(("/f/NotoSansCJK-Regular.ttc", 0)));
        assert_eq!(melhor_fonte("0\tBold\t/f/a.ttf\n"), Some(("/f/a.ttf", 0)));
        assert_eq!(melhor_fonte(""), None);
        assert_eq!(melhor_fonte("lixo\n"), None);
    }

    fn quadro(ctx: &egui::Context, tempo: f64, events: Vec<egui::Event>, conteudo: impl FnMut(&mut Ui)) {
        let entrada = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))),
            time: Some(tempo),
            events,
            ..Default::default()
        };
        let mut saida = ctx.run_ui(entrada, conteudo);
        saida.textures_delta.clear();
    }

    fn botao_esquerdo(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }
    }

    /// The second click of a double click lands on whatever replaced the first button.
    #[test]
    fn clicou_ignora_o_segundo_clique() {
        let ctx = egui::Context::default();
        let pos = egui::pos2(20.0, 10.0);
        let mut vistos = Vec::new();
        let passos = [
            vec![egui::Event::PointerMoved(pos)],
            vec![botao_esquerdo(pos, true)],
            vec![botao_esquerdo(pos, false)],
            vec![botao_esquerdo(pos, true)],
            vec![botao_esquerdo(pos, false)],
        ];
        for (i, ev) in passos.into_iter().enumerate() {
            quadro(&ctx, i as f64 * 0.05, ev, |ui| {
                let r = ui.button("Transmitir");
                if r.clicked() {
                    vistos.push(clicou(&r));
                }
            });
        }
        assert_eq!(vistos, [true, false]);
    }

    /// Focus by keyboard, by code or by a click selects the whole code, so a paste replaces it.
    #[test]
    fn campo_focado_seleciona_tudo() {
        for por_clique in [false, true] {
            let ctx = egui::Context::default();
            let mut texto = String::from("antigo");
            let mut pos = egui::Pos2::ZERO;
            let mut campo = |ui: &mut Ui, pedir: bool, texto: &mut String| {
                let r = ui.text_edit_singleline(texto);
                if pedir {
                    r.request_focus();
                }
                selecionar_ao_focar(ui, &r, texto);
                pos = r.rect.center();
            };
            quadro(&ctx, 0.0, vec![], |ui| campo(ui, false, &mut texto));
            let p = egui::pos2(40.0, 10.0);
            if por_clique {
                quadro(&ctx, 0.1, vec![egui::Event::PointerMoved(p), botao_esquerdo(p, true)], |ui| campo(ui, false, &mut texto));
                quadro(&ctx, 0.2, vec![botao_esquerdo(p, false)], |ui| campo(ui, false, &mut texto));
            } else {
                quadro(&ctx, 0.1, vec![], |ui| campo(ui, true, &mut texto));
            }
            quadro(&ctx, 0.3, vec![egui::Event::Paste("novo".into())], |ui| campo(ui, false, &mut texto));
            assert_eq!(texto, "novo", "por_clique={por_clique}");
        }
    }

    /// Linux pastes the primary selection with the middle button: the app's own "select all" must not fill it with the
    /// old code, and what the person selects still does.
    #[test]
    fn so_a_selecao_da_pessoa_vai_para_a_selecao_primaria() {
        let ctx = egui::Context::default();
        let mut texto = String::from("um codigo bem comprido");
        let mut primaria = Vec::new();
        let mut tempo = 0.0;
        let mut passo = |events: Vec<egui::Event>, pedir: bool| {
            tempo += 0.1;
            let entrada = egui::RawInput { events, time: Some(tempo), ..Default::default() };
            let mut saida = ctx.run_ui(entrada, |ui| {
                let r = ui.text_edit_singleline(&mut texto);
                if pedir {
                    r.request_focus();
                }
                selecionar_ao_focar(ui, &r, &texto);
            });
            saida.textures_delta.clear();
            for c in saida.platform_output.commands {
                if let egui::OutputCommand::TextSelectionSettled(s) = c {
                    primaria.push(s);
                }
            }
            primaria.clone()
        };
        passo(vec![], false);
        passo(vec![], true);
        passo(vec![], false);
        assert_eq!(passo(vec![], false), Vec::<String>::new());
        let (a, b) = (egui::pos2(12.0, 10.0), egui::pos2(60.0, 10.0));
        passo(vec![egui::Event::PointerMoved(a), botao_esquerdo(a, true)], false);
        passo(vec![egui::Event::PointerMoved(b)], false);
        passo(vec![botao_esquerdo(b, false)], false);
        let arrastado = passo(vec![], false);
        assert!(arrastado.len() == 1 && "um codigo bem comprido".contains(&arrastado[0]), "{arrastado:?}");
    }

    /// A code pasted over the focused field takes it over, however the cursor was left.
    #[test]
    fn colar_um_codigo_troca_o_campo_inteiro() {
        let id = iroh::SecretKey::generate().public();
        let nome = "mkv-live-0123456789abcdef0123456789abcdef";
        let codigo = iroh_live::layout::LiveLayout::default().ticket(id, nome).unwrap().to_string();
        let ctx = egui::Context::default();
        let mut texto = String::from("velho");
        let mut id = egui::Id::NULL;
        let mut passo = |events: Vec<egui::Event>, texto: &mut String| {
            quadro(&ctx, 0.0, events, |ui| {
                let r = ui.text_edit_singleline(texto);
                id = r.id;
                r.request_focus();
                colar_codigo(ui, &r, texto);
            });
            egui::TextEdit::load_state(&ctx, id).and_then(|e| e.cursor.char_range()).map(|s| s.primary.index.0)
        };
        passo(vec![], &mut texto);
        passo(vec![tecla(egui::Key::Home, true), tecla(egui::Key::ArrowRight, true)], &mut texto);
        // Anything else is pasted where the cursor is.
        passo(vec![egui::Event::Paste("ab".into())], &mut texto);
        assert_eq!(texto, "vabelho");
        passo(vec![egui::Event::Paste(format!("entra aí: {codigo}"))], &mut texto);
        assert_eq!(texto, codigo);
        // A middle click pastes where it clicks: the cursor must still end up after the whole code.
        let meio = egui::pos2(40.0, 10.0);
        let botao = |pressed| egui::Event::PointerButton { pos: meio, button: egui::PointerButton::Middle, pressed, modifiers: Default::default() };
        passo(vec![egui::Event::PointerMoved(meio)], &mut texto);
        passo(vec![botao(true), egui::Event::Paste(codigo.clone())], &mut texto);
        passo(vec![botao(false)], &mut texto);
        assert_eq!(passo(vec![], &mut texto), Some(codigo.chars().count()));
        assert_eq!(texto, codigo);
    }

    /// A selection the person dragged while focusing the field is theirs to keep.
    #[test]
    fn campo_focado_mantem_o_que_foi_arrastado() {
        let ctx = egui::Context::default();
        let mut texto = String::from("um codigo bem comprido");
        let campo = |ui: &mut Ui, texto: &mut String| {
            let r = ui.text_edit_singleline(texto);
            selecionar_ao_focar(ui, &r, texto);
        };
        quadro(&ctx, 0.0, vec![], |ui| campo(ui, &mut texto));
        let (a, b) = (egui::pos2(12.0, 10.0), egui::pos2(60.0, 10.0));
        quadro(&ctx, 0.1, vec![egui::Event::PointerMoved(a), botao_esquerdo(a, true)], |ui| campo(ui, &mut texto));
        quadro(&ctx, 0.2, vec![egui::Event::PointerMoved(b)], |ui| campo(ui, &mut texto));
        quadro(&ctx, 0.3, vec![botao_esquerdo(b, false)], |ui| campo(ui, &mut texto));
        quadro(&ctx, 0.4, vec![egui::Event::Paste("X".into())], |ui| campo(ui, &mut texto));
        assert!(texto.contains('X') && texto.len() > 1, "{texto}");
    }

    fn tecla(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() }
    }

    /// Holding Enter on "Assistir" must not press the "Cancelar" that takes its place.
    #[test]
    fn clicou_ignora_tecla_segurada() {
        for k in [egui::Key::Enter, egui::Key::Space] {
            let ctx = egui::Context::default();
            let mut vistos = Vec::new();
            for (i, ev) in [vec![], vec![tecla(k, true)], vec![tecla(k, true)]].into_iter().enumerate() {
                quadro(&ctx, i as f64 * 0.5, ev, |ui| {
                    let r = ui.button("Assistir");
                    r.request_focus();
                    if r.clicked() {
                        vistos.push(clicou(&r));
                    }
                });
            }
            assert_eq!(vistos, [true, false], "{k:?}");
        }
    }

    #[test]
    fn duplo_clique_so_se_o_primeiro_foi_no_video() {
        let ctx = egui::Context::default();
        let pos = egui::pos2(20.0, 10.0);
        let mut tempo = 0.0;
        // Presses and releases at the same spot; the widget under it is `video` or the button that was there.
        let mut clicar = |video: bool| {
            let mut duplo = false;
            for ev in [vec![egui::Event::PointerMoved(pos)], vec![botao_esquerdo(pos, true)], vec![botao_esquerdo(pos, false)]] {
                tempo += 0.03;
                quadro(&ctx, tempo, ev, |ui| {
                    if video {
                        let (_, r) = ui.allocate_exact_size(vec2(200.0, 100.0), Sense::click());
                        duplo |= duplo_clique(ui, &r);
                    } else {
                        let _ = ui.button("Parar transmissão");
                    }
                });
            }
            duplo
        };
        assert!(!clicar(false));
        assert!(!clicar(true), "the first click was on the button");
        assert!(!clicar(false));
        let clicar_video = |t: f64| {
            let mut duplo = false;
            for (i, ev) in [vec![egui::Event::PointerMoved(pos)], vec![botao_esquerdo(pos, true)], vec![botao_esquerdo(pos, false)]].into_iter().enumerate() {
                quadro(&ctx, t + i as f64 * 0.03, ev, |ui| {
                    let (_, r) = ui.allocate_exact_size(vec2(200.0, 100.0), Sense::click());
                    duplo |= duplo_clique(ui, &r);
                });
            }
            duplo
        };
        assert!(!clicar_video(10.0));
        assert!(clicar_video(10.1));
    }

    /// The bundled fonts alone draw emoji; other scripts come from the system, into every family.
    #[test]
    fn fontes_cobrem_emoji_e_cjk() {
        let familias = [FontFamily::Proportional, FontFamily::Monospace, forte_familia(), display_familia()];
        let tem = |ctx: &egui::Context, familia: &FontFamily, c: &str| ctx.fonts_mut(|f| f.has_glyphs(&FontId::new(14.0, familia.clone()), c));
        let ctx = egui::Context::default();
        ctx.set_fonts(fontes_embutidas());
        quadro(&ctx, 0.0, vec![], |_| {});
        for familia in &familias {
            assert!(tem(&ctx, familia, "🎮"), "emoji em {familia:?}");
        }
        // The CJK font is the machine's: nothing to check where fontconfig has none.
        #[cfg(not(windows))]
        if perguntar_fc(&egui::Context::default(), '日').is_some() {
            let ctx = egui::Context::default();
            aplicar_tema(&ctx);
            quadro(&ctx, 0.0, vec![], |_| {});
            for familia in &familias {
                assert!(tem(&ctx, familia, "日"), "CJK em {familia:?}");
            }
        }
    }

    /// egui draws a disabled button with the `inactive` look, so the disabled colours go there.
    #[test]
    fn botao_desabilitado_parece_desabilitado() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        quadro(&ctx, 0.0, vec![], |_| {});
        let mut rects = [Rect::NOTHING; 2];
        let entrada = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))), ..Default::default() };
        let mut saida = ctx.run_ui(entrada, |ui| {
            travados(ui, true, |ui| {
                rects = [primario(ui, "Transmitir").rect, secundario(ui, "Atualizar listas").rect];
            });
        });
        saida.textures_delta.clear();
        let quadro_de = |alvo: Rect| {
            saida
                .shapes
                .iter()
                .find_map(|c| match &c.shape {
                    Shape::Rect(r) if (r.rect.center() - alvo.center()).length() < 1.0 => Some((r.fill, r.stroke.color)),
                    _ => None,
                })
                .expect("the button's frame")
        };
        assert_eq!(quadro_de(rects[0]), (SANGUE, SANGUE));
        assert_eq!(quadro_de(rects[1]).1, LINHA);
    }

    /// At the end of a full row a button moves to the next one, it does not break its label letter by letter.
    #[test]
    fn botao_no_fim_da_linha_nao_espreme_o_rotulo() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        for _ in 0..2 {
            quadro(&ctx, 0.0, vec![], |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.allocate_space(vec2(ui.available_width() - 30.0, 20.0));
                    let r = secundario(ui, "Entendi").rect;
                    assert!(r.width() > 60.0 && r.height() < 41.0, "{r:?}");
                });
            });
        }
    }

    /// At 560 px a long message ends near the edge: "Entendi" goes to the next row, inside the alert.
    #[test]
    fn alerta_estreito_nao_vaza() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let msg = "A captura de vídeo parou: cannot start capture from a minimized or hidden window. Clique em Parar e transmita de novo.";
        for _ in 0..2 {
            quadro(&ctx, 0.0, vec![], |_| {});
        }
        for largura in (300..=396).step_by(4) {
            quadro(&ctx, 0.0, vec![], |ui| {
                ui.set_max_width(largura as f32);
                let usado = ui.scope(|ui| alerta(ui, msg)).response.rect.width();
                assert!(usado <= largura as f32 + 0.5, "{usado} em {largura}");
            });
        }
    }

    /// Rows are laid out left to right, so the room for the buttons on the right has to be known.
    #[test]
    fn largura_dos_botoes_confere() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        for _ in 0..2 {
            quadro(&ctx, 0.0, vec![], |ui| {
                for tam in [14.0, 18.0] {
                    for texto in ["Copiar", "Parar transmissão", "x"] {
                        let previsto = largura_botoes(ui, &[texto], tam) - ui.spacing().item_spacing.x;
                        let real = secundario_tam(ui, texto, tam).rect.width();
                        assert!((previsto - real).abs() < 0.6, "{texto} {tam}: {previsto} != {real}");
                    }
                }
            });
        }
    }

    /// A long panel pushes the alert below the fold: it scrolls into view once, then leaves the person alone.
    #[test]
    fn alerta_rola_uma_vez() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let mut deslocamento = 0.0;
        let mut passo = |t: f64, voltar: bool| {
            quadro(&ctx, t, vec![], |ui| {
                let mut area = egui::ScrollArea::vertical().animated(false);
                if voltar {
                    area = area.vertical_scroll_offset(0.0);
                }
                let s = area.show(ui, |ui| {
                    let topo = ui.cursor().top();
                    ui.add_space(500.0);
                    alerta(ui, "Sem resposta do transmissor.");
                    topo
                });
                deslocamento = s.inner_rect.top() - s.inner;
            });
            deslocamento
        };
        for i in 0..3 {
            passo(i as f64 * 0.1, false);
        }
        assert!(passo(0.3, false) > 100.0);
        passo(0.4, true);
        passo(0.5, false);
        assert!(passo(0.6, false) < 1.0);
    }

    #[test]
    fn texto_rendicao_explica_o_porque() {
        let r = ["1080p".to_string(), "720p".to_string()];
        assert_eq!(texto_rendicao(None, Some("720p"), &r), "Exibindo 720p");
        assert_eq!(texto_rendicao(Some("720p"), Some("720p"), &r), "Exibindo 720p");
        assert_eq!(texto_rendicao(Some("1080p"), Some("720p"), &r), "Exibindo 720p, trocando para 1080p");
        assert_eq!(texto_rendicao(Some("480p"), Some("720p"), &r), "Exibindo 720p: 480p não está disponível");
        assert_eq!(texto_rendicao(Some("1080p"), None, &r), "Aguardando vídeo");
    }

    #[test]
    fn texto_conexao_formata() {
        assert_eq!(texto_conexao(Duration::from_millis(42)), "Direto, ping 42 ms");
        assert_eq!(texto_conexao(Duration::ZERO), "Direto");
        assert_eq!(texto_conexao(Duration::from_micros(1500)), "Direto, ping 2 ms");
    }

    /// At the 560 px minimum window a long alert wraps and both buttons stay inside the strip.
    #[test]
    fn linha_transmitindo_cabe_em_560() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let texto = "A captura de vídeo parou: Erro: device failed: capture thread exited before negotiating a format. Clique em Parar e transmita de novo.";
        let entrada = || egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(544.0, 400.0))), ..Default::default() };
        let (mut usado, mut medido) = (Rect::NOTHING, 0.0);
        // Two passes: the fonts set by the theme are only there from the first one on.
        for _ in 0..2 {
            let mut saida = ctx.run_ui(entrada(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.spacing_mut().interact_size.y = 24.0;
                    let fonte = egui::TextStyle::Body.resolve(ui.style());
                    let largura = ui.available_width() - largura_botoes(ui, &["Copiar", "Parar transmissão"], tam_faixa(ui.available_width()));
                    medido = ui.painter().layout(texto.into(), fonte, CREME, largura).size().y.ceil().max(24.0);
                    let antes = ui.cursor().min;
                    linha_transmitindo(ui, texto, medido, false);
                    usado = Rect::from_min_max(antes, ui.min_rect().max);
                });
            });
            saida.textures_delta.clear();
        }
        assert!(usado.right() <= 544.5, "{usado:?}");
        assert!(usado.height() <= medido + 0.5, "medido {medido}, usado {}", usado.height());
    }

    #[test]
    fn anel_so_apos_teclado() {
        assert!(!modo_teclado(false, false, false));
        assert!(modo_teclado(false, true, false));
        assert!(modo_teclado(true, false, false));
        assert!(!modo_teclado(true, false, true));
        assert!(!modo_teclado(false, true, true));
    }

    #[test]
    fn sem_imagem_depois_de_3s() {
        assert_eq!(texto_sem_imagem(Duration::from_millis(2900)), None);
        assert_eq!(texto_sem_imagem(Duration::from_secs(5)), Some("Sem imagem há 5 s".into()));
    }

    #[test]
    fn vigia_conta_relay_sem_rtt() {
        // A relayed link with no rtt reads as `(true, ZERO)`: the vigia must still count it.
        let t0 = Instant::now();
        let mut v = VigiaRelay::default();
        let leitura = Some((true, Duration::ZERO));
        assert!(!v.ver(leitura.map(|(relay, _)| relay), t0));
        assert!(v.ver(leitura.map(|(relay, _)| relay), t0 + crate::assistir::TOLERANCIA_RELAY));
    }

    #[test]
    fn vigia_relay_tolera_3s() {
        let t0 = Instant::now();
        let mut v = VigiaRelay::default();
        assert!(!v.ver(Some(true), t0));
        assert!(!v.ver(Some(true), t0 + Duration::from_millis(2900)));
        assert!(v.ver(Some(true), t0 + Duration::from_secs(3)));
        let mut v = VigiaRelay::default();
        assert!(!v.ver(Some(true), t0));
        assert!(!v.ver(Some(false), t0 + Duration::from_secs(2)));
        assert!(!v.ver(Some(true), t0 + Duration::from_secs(4)));
        // `None` (no reading) resets too.
        assert!(!v.ver(None, t0 + Duration::from_secs(5)));
        assert!(!v.ver(Some(true), t0 + Duration::from_secs(6)));
    }

    #[test]
    fn cores_ceu_por_estado() {
        assert_eq!(cores_ceu(Ceu::Pronto), (Color32::from_rgb(0x1c, 0x0d, 0x0e), LINHA));
        assert_eq!(cores_ceu(Ceu::Conectando), (Color32::from_rgb(0x3d, 0x12, 0x14), SILHUETA));
        assert_eq!(cores_ceu(Ceu::AoVivo), (SANGUE, SILHUETA));
    }

    #[test]
    fn contraste_dos_tokens() {
        let rgb = Color32::from_rgb;
        for fundo in [NOITE, VERMELHO, SANGUE, rgb(0x1c, 0x0d, 0x0e), rgb(0x3d, 0x12, 0x14)] {
            assert!(contraste(CREME, fundo) >= 4.5, "CREME sobre {fundo:?}");
        }
        assert!(contraste(CREME_SUAVE, NOITE) >= 4.5);
        assert!(contraste(VERMELHO_VIVO, NOITE) >= 3.0);
        assert!((contraste(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.01);
    }

    #[test]
    fn perfil_do_pronto_aparece_sobre_o_ceu() {
        // Premultiplied colour over the opaque sky: out = c + sky * (1 - a).
        let (ceu, _) = cores_ceu(Ceu::Pronto);
        let c = perfil_pronto();
        let k = 1.0 - c.a() as f32 / 255.0;
        let m = |a: u8, b: u8| (a as f32 + b as f32 * k).round() as u8;
        let plano = Color32::from_rgb(m(c.r(), ceu.r()), m(c.g(), ceu.g()), m(c.b(), ceu.b()));
        assert!(contraste(plano, ceu) >= 3.0, "{}", contraste(plano, ceu));
        assert!(contraste(plano, SILHUETA) >= 3.0, "{}", contraste(plano, SILHUETA));
    }

    fn com_leitor(ctx: &egui::Context, conteudo: impl FnMut(&mut Ui)) -> Vec<egui::accesskit::Node> {
        ctx.enable_accesskit();
        let entrada = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))), ..Default::default() };
        let mut saida = ctx.run_ui(entrada, conteudo);
        saida.textures_delta.clear();
        saida.platform_output.accesskit_update.expect("accesskit").nodes.into_iter().map(|(_, n)| n).collect()
    }

    /// A `Label` takes its name from the value, so the counting seconds would be read on every tick.
    #[test]
    fn aviso_congelada_tem_nome_fixo() {
        let ctx = egui::Context::default();
        let nos = com_leitor(&ctx, |ui| aviso_congelada(ui, "Sem imagem há 5 s"));
        let n = nos.iter().find(|n| n.label() == Some("Sem imagem")).expect("the notice");
        assert_eq!(n.role(), egui::accesskit::Role::Status);
        assert_eq!(n.live(), Some(egui::accesskit::Live::Polite));
        assert_eq!(n.value(), None);
    }

    #[test]
    fn aba_diz_qual_esta_selecionada() {
        let ctx = egui::Context::default();
        let nos = com_leitor(&ctx, |ui| {
            aba(ui, true, "Transmitir");
            aba(ui, false, "Assistir");
        });
        for (nome, ativa) in [("Transmitir", true), ("Assistir", false)] {
            let n = nos.iter().find(|n| n.role() == egui::accesskit::Role::Tab && n.label() == Some(nome)).expect(nome);
            assert_eq!(n.is_selected(), Some(ativa), "{nome}");
            assert_eq!(n.toggled(), None, "{nome}");
        }
    }

    /// One pass per video frame: an immediate request makes egui paint twice.
    #[test]
    fn quadro_de_video_pede_um_desenho_so() {
        let ctx = egui::Context::default();
        for i in 0..4 {
            quadro(&ctx, i as f64 * 0.1, vec![], |_| {});
        }
        assert!(!ctx.has_requested_repaint());
        let pedidos = Arc::new(Mutex::new(Vec::new()));
        let vistos = pedidos.clone();
        ctx.set_request_repaint_callback(move |i| vistos.lock().unwrap().push(i.delay));
        acordar(&ctx);
        quadro(&ctx, 1.0, vec![], |_| {});
        let pedidos = pedidos.lock().unwrap();
        assert!(pedidos.len() == 1 && pedidos[0] > Duration::ZERO, "{pedidos:?}");
        assert!(!ctx.has_requested_repaint());
    }

    /// Frames of a video that is not on screen (the other tab) must not repaint the window.
    #[test]
    fn so_o_video_visivel_pede_desenho() {
        let ctx = egui::Context::default();
        for i in 0..4 {
            quadro(&ctx, i as f64 * 0.1, vec![], |_| {});
        }
        let pedidos = Arc::new(Mutex::new(0));
        let vistos = pedidos.clone();
        ctx.set_request_repaint_callback(move |_| *vistos.lock().unwrap() += 1);
        let despertador = Despertador::default();
        let mut tempo = 1.0;
        let mut chegou = |desenhado: bool| {
            if desenhado {
                despertador.desenhou();
            }
            let antes = *pedidos.lock().unwrap();
            despertador.quadro(&ctx);
            let depois = *pedidos.lock().unwrap();
            tempo += 0.1;
            quadro(&ctx, tempo, vec![], |_| {});
            depois - antes
        };
        assert_eq!(chegou(true), 1);
        // Nothing drew the video since the last wake: it is hidden.
        assert_eq!(chegou(false), 0);
        assert_eq!(chegou(false), 0);
        // Drawn again, it is woken again.
        assert_eq!(chegou(true), 1);
    }

    /// Overwriting a font of the person's own with the app open must not reach what was loaded.
    #[cfg(not(windows))]
    #[test]
    fn fonte_de_fora_do_sistema_e_lida_inteira() {
        let arquivo = std::env::temp_dir().join(format!("mkv-live-fonte-{}", std::process::id()));
        std::fs::write(&arquivo, b"antes").unwrap();
        let bytes = mapear(arquivo.to_str().unwrap()).expect("font bytes");
        std::fs::write(&arquivo, b"nova").unwrap();
        std::fs::remove_file(&arquivo).unwrap();
        assert_eq!(bytes, b"antes");
    }

    /// Tab reaches what is below the fold, and the wheel is free again afterwards.
    #[test]
    fn rolagem_segue_o_foco_do_teclado() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let mut deslocamento = 0.0;
        let mut passo = |t: f64, events: Vec<egui::Event>, voltar: bool| {
            let mut tela = Rect::NOTHING;
            let mut focado = None;
            quadro(&ctx, t, events, |ui| {
                // A header control outside the scroll area must not move it.
                egui::Panel::top("cabeca").show(ui, |ui| {
                    let _ = ui.button("aba");
                });
                let mut area = egui::ScrollArea::vertical().animated(false);
                if voltar {
                    area = area.vertical_scroll_offset(0.0);
                }
                let s = area.show(ui, |ui| {
                    let topo = ui.cursor().top();
                    for i in 0..20 {
                        let r = ui.button(format!("botão {i}"));
                        if r.has_focus() {
                            focado = Some(r.rect);
                        }
                    }
                    seguir_foco(ui);
                    topo
                });
                deslocamento = s.inner_rect.top() - s.inner;
                tela = s.inner_rect;
            });
            (deslocamento, focado, tela)
        };
        let mut t = 0.0;
        let mut tab = |passo: &mut dyn FnMut(f64, Vec<egui::Event>, bool) -> (f32, Option<Rect>, Rect)| {
            let mut ultimo = (0.0, None, Rect::NOTHING);
            for ev in [vec![tecla(egui::Key::Tab, true)], vec![tecla(egui::Key::Tab, false)], vec![]] {
                t += 0.1;
                ultimo = passo(t, ev, false);
            }
            ultimo
        };
        passo(0.0, vec![], false);
        let mut fim: (f32, Option<Rect>, Rect) = (0.0, None, Rect::NOTHING);
        for _ in 0..15 {
            fim = tab(&mut passo);
        }
        let (offset, focado, tela) = fim;
        let focado = focado.expect("a button has the focus");
        assert!(offset > 100.0 && tela.expand(1.0).contains_rect(focado), "{offset} {focado:?} {tela:?}");
        for _ in 0..6 {
            fim = tab(&mut passo);
        }
        // Past the last button the focus goes to the header: in view already, the content stays.
        let depois = tab(&mut passo);
        assert!(depois.1.is_none() && depois.0 == fim.0, "{} != {}", depois.0, fim.0);
        // Scrolled back by the person: the same focus must not drag the view again.
        passo(10.0, vec![], true);
        passo(10.1, vec![], false);
        assert!(passo(10.2, vec![], false).0 < 1.0);
    }

    /// 106 monospace letters are three full lines and one letter: a little smaller, three lines.
    #[test]
    fn codigo_nao_deixa_uma_letra_sozinha() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let codigo = "a".repeat(106);
        for i in 0..2 {
            quadro(&ctx, i as f64, vec![], |ui| {
                let linhas = |ui: &Ui, tam, largura| ui.painter().layout_job(job_codigo(&codigo, tam, largura)).rows.len();
                let tam = tam_codigo(ui, &codigo, 862.0, 40.0);
                assert!(tam < 40.0 && tam > 38.0, "{tam}");
                assert_eq!(linhas(ui, tam, 862.0), 3);
                assert_eq!(tam_codigo(ui, &codigo, 462.0, 28.0), 28.0);
                assert_eq!(tam_codigo(ui, &codigo, 100_000.0, 40.0), 40.0);
            });
        }
    }

    /// The open list is as wide as the field it drops from.
    #[test]
    fn lista_aberta_tem_a_largura_do_campo() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let mut campo = (egui::Id::NULL, 0.0);
        for i in 0..4 {
            quadro(&ctx, i as f64 * 0.1, vec![], |ui| {
                let r = egui::ComboBox::from_id_salt("c")
                    .width(200.0)
                    .truncate()
                    .selected_text("x")
                    .show_ui(ui, |ui| {
                        itens_truncados(ui, 200.0);
                        let _ = ui.selectable_label(true, "Janela: um nome comprido demais para caber no campo");
                    })
                    .response;
                campo = (r.id.with("popup"), r.rect.width());
                if i == 1 {
                    egui::Popup::open_id(ui.ctx(), campo.0);
                }
            });
        }
        let aberta = ctx.memory(|m| m.area_rect(campo.0)).expect("open list").width();
        assert!((aberta - campo.1).abs() < 0.5, "lista {aberta}, campo {}", campo.1);
    }

    /// The percentage box has one width and sits against the right edge, whatever it says.
    #[test]
    fn volume_encosta_na_direita() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        for mut pct in [0, 100, 0, 100] {
            quadro(&ctx, 0.0, vec![], |ui| {
                let direita = ui.cursor().left() + LARG_VOLUME;
                let r = volume(ui, &mut pct);
                assert!((r.rect.right() - direita).abs() < 0.6, "{pct}: {} != {direita}", r.rect.right());
            });
        }
    }

    /// The theme paints disabled widgets with `inactive`, so locked selects dim border and arrow there.
    #[test]
    fn travados_apaga_borda_e_seta() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        quadro(&ctx, 0.0, vec![], |ui| {
            travados(ui, true, |ui| {
                let w = &ui.visuals().widgets.inactive;
                assert_eq!((w.bg_stroke.color, w.fg_stroke.color), (LINHA, CREME_SUAVE));
            });
            travados(ui, false, |ui| assert_eq!(ui.visuals().widgets.inactive.bg_stroke.color, CREME_SUAVE));
        });
    }

    /// "Entendi" sits at the right, centred on the message, never in the middle of the text.
    #[test]
    fn entendi_fica_a_direita_no_meio() {
        let ctx = egui::Context::default();
        aplicar_tema(&ctx);
        let msg = "A captura de vídeo parou: cannot start capture from a minimized or hidden window. Clique em Parar e transmita de novo. ".repeat(2);
        ctx.enable_accesskit();
        let mut nos = Vec::new();
        for i in 0..3 {
            let entrada = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(496.0, 400.0))),
                time: Some(i as f64),
                ..Default::default()
            };
            let mut saida = ctx.run_ui(entrada, |ui| {
                alerta(ui, &msg);
            });
            saida.textures_delta.clear();
            nos = saida.platform_output.accesskit_update.expect("accesskit").nodes;
        }
        let caixa = |achar: &dyn Fn(&egui::accesskit::Node) -> bool| nos.iter().find(|(_, n)| achar(n)).and_then(|(_, n)| n.bounds()).expect("node");
        let botao = caixa(&|n| n.label() == Some("ENTENDI"));
        let texto = caixa(&|n| n.value() == Some(msg.as_str()));
        let titulo = caixa(&|n| n.value() == Some("ALERTA"));
        let meio = |a: f64, b: f64| (a + b) / 2.0;
        assert!(botao.x0 >= texto.x1, "{botao:?} {texto:?}");
        assert!((meio(botao.y0, botao.y1) - meio(titulo.y0, texto.y1)).abs() < 1.5, "{botao:?} {titulo:?} {texto:?}");
    }

    /// Right click, "Colar", and the clipboard replaces the code.
    #[test]
    fn colar_pelo_menu_substitui_o_codigo() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut texto = String::from("antigo");
        let mut pedidos = Vec::new();
        let mut primaria = Vec::new();
        let mut tempo = 0.0;
        let mut passo = |events: Vec<egui::Event>, texto: &mut String| {
            tempo += 0.1;
            let entrada = egui::RawInput { events, time: Some(tempo), ..Default::default() };
            let mut saida = ctx.run_ui(entrada, |ui| {
                let r = ui.text_edit_singleline(texto);
                menu_colar(&r, texto);
                selecionar_ao_focar(ui, &r, texto);
            });
            saida.textures_delta.clear();
            pedidos.extend(saida.viewport_output.into_values().flat_map(|v| v.commands));
            primaria.extend(saida.platform_output.commands.into_iter().filter(|c| matches!(c, egui::OutputCommand::TextSelectionSettled(_))));
            saida.platform_output.accesskit_update.expect("accesskit").nodes
        };
        let botao = |pos, button, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
        let campo = egui::pos2(40.0, 10.0);
        passo(vec![], &mut texto);
        passo(vec![egui::Event::PointerMoved(campo), botao(campo, egui::PointerButton::Secondary, true)], &mut texto);
        passo(vec![botao(campo, egui::PointerButton::Secondary, false)], &mut texto);
        let nos = passo(vec![], &mut texto);
        let caixa = nos.iter().find(|(_, n)| n.label() == Some("Colar")).and_then(|(_, n)| n.bounds()).expect("menu");
        let item = egui::pos2((caixa.x0 + caixa.x1) as f32 / 2.0, (caixa.y0 + caixa.y1) as f32 / 2.0);
        passo(vec![egui::Event::PointerMoved(item), botao(item, egui::PointerButton::Primary, true)], &mut texto);
        passo(vec![botao(item, egui::PointerButton::Primary, false)], &mut texto);
        // The app selected it all: nothing for the primary selection while the clipboard is on its way.
        passo(vec![], &mut texto);
        passo(vec![egui::Event::Paste("novo".into())], &mut texto);
        assert_eq!(texto, "novo");
        assert!(pedidos.contains(&egui::ViewportCommand::RequestPaste), "{pedidos:?}");
        assert!(primaria.is_empty(), "{primaria:?}");
    }
}
