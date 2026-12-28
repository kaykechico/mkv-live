#[cfg(target_os = "linux")]
use iroh_live::media::video::capture::portal;
use std::time::Duration;
use iroh_live::media::{
    AudioEncoding, Delay, Rate, VideoEncoding, VideoRendition,
    audio::capture::Source as AudioSource,
    video::{FrameRate, Size, capture::{Config as VideoConfig, DisplaySelection, Source as VideoSource}},
};

/// Player jitter window: 30 ms floor, 150 ms ceiling before media is skipped.
pub const LATENCIA: Delay = Delay { min: Some(Duration::from_millis(30)), max: Some(Duration::from_millis(150)) };

pub fn audio_encoding() -> AudioEncoding {
    let mut a = AudioEncoding::music();
    a.config.frame_duration = Duration::from_millis(10);
    a.group_span = Duration::from_millis(20);
    a
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Qualidade { Alta, Media }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rendicao { pub nome: &'static str, pub largura: u32, pub altura: u32, pub fps: u32, pub kbps: u64 }

/// The source fitted in a rung's box, turned for a portrait source: same shape, never upscaled, even sides.
fn caber((mut bl, mut ba): (u32, u32), (l, a): (u32, u32)) -> (u32, u32) {
    if a > l {
        (bl, ba) = (ba, bl);
    }
    let escala = (f64::from(bl) / f64::from(l.max(1))).min(f64::from(ba) / f64::from(a.max(1))).min(1.0);
    let par = |lado: u32| ((f64::from(lado) * escala / 2.0).round() as u32 * 2).min(lado & !1).max(2);
    (par(l), par(a))
}

/// The rungs for a source of `fonte` pixels.
pub fn rendicoes(q: Qualidade, fonte: (u32, u32)) -> Vec<Rendicao> {
    let r = |nome, largura, altura, fps, kbps| {
        let (largura, altura) = caber((largura, altura), fonte);
        Rendicao { nome, largura, altura, fps, kbps }
    };
    // Comes out at 30 fps and 2250 kbps. Asking for 30 of a 60 fps source drops the frame that arrives microseconds
    // early and takes the third, 20 to 30 fps at random; 40 takes every second one.
    let menor = r("480p", 854, 480, 40, 3000);
    match q {
        Qualidade::Alta => vec![r("1080p", 1920, 1080, 60, 10000), r("720p", 1280, 720, 60, 6000), menor],
        Qualidade::Media => vec![r("720p", 1280, 720, 60, 6000), menor],
    }
}

/// "1080p/1", the name the library gives a rebuilt rung, is still "1080p" to people.
pub fn nome_curto(nome: &str) -> &str {
    nome.split_once('/').map_or(nome, |(curto, _)| curto)
}

pub fn qualidade_efetiva(pedida: Qualidade, hw: bool) -> (Qualidade, Option<&'static str>) {
    if pedida == Qualidade::Alta && !hw {
        (Qualidade::Media, Some("O app não conseguiu comprimir pela placa: usando qualidade Média."))
    } else {
        (pedida, None)
    }
}

pub fn video_encoding(q: Qualidade, fonte: (u32, u32)) -> VideoEncoding {
    VideoEncoding::ladder(rendicoes(q, fonte).into_iter().map(|r| {
        let mut v = VideoRendition::new(r.nome)
            .with_size(Size::new(r.largura, r.altura))
            .with_rate(FrameRate::new(r.fps, 1).expect("fps valido"));
        v.config.bitrate = Some(Rate::from_kbps(r.kbps));
        v.config.join = Duration::from_secs(2);
        v.config.backend = iroh_live::media::video::encode::Backend::Auto;
        v
    }))
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FonteVideo { SeletorTela, SeletorJanela, Tela { id: String, nome: String }, Janela { id: String, nome: String } }
impl FonteVideo {
    pub fn rotulo(&self) -> String {
        match self {
            Self::SeletorTela => "Escolher tela".into(),
            Self::SeletorJanela => "Escolher janela".into(),
            Self::Tela { nome, .. } => format!("Tela: {nome}"),
            Self::Janela { nome, .. } => format!("Janela: {nome}"),
        }
    }

    /// What stays the same from one read of the lists to the next: a window's title does not.
    pub fn chave(&self) -> (std::mem::Discriminant<Self>, &str) {
        let id = match self {
            Self::Tela { id, .. } | Self::Janela { id, .. } => id,
            Self::SeletorTela | Self::SeletorJanela => "",
        };
        (std::mem::discriminant(self), id)
    }

    pub fn config(&self) -> VideoConfig {
        let source = match self {
            #[cfg(target_os = "linux")]
            Self::SeletorTela => VideoSource::Portal(portal::Selection::new(portal::Kind::Screen)),
            #[cfg(target_os = "linux")]
            Self::SeletorJanela => VideoSource::Portal(portal::Selection::new(portal::Kind::Window)),
            #[cfg(not(target_os = "linux"))]
            Self::SeletorTela | Self::SeletorJanela => VideoSource::Display(DisplaySelection::default()),
            Self::Tela { id, .. } => VideoSource::Display(DisplaySelection::new(id.clone())),
            Self::Janela { id, .. } => VideoSource::Window(id.clone()),
        };
        // 60 fps: a captura nunca pode ser mais lenta que a maior rendition (validate).
        let mut c = VideoConfig::default();
        c.source = source;
        c.framerate = Some(FrameRate::new(60, 1).expect("60 fps"));
        c
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FonteAudio { Programa { id: String, nome: String }, Sistema, Nenhum }
impl FonteAudio {
    pub fn rotulo(&self) -> String {
        match self {
            Self::Programa { nome, .. } => format!("Programa: {nome}"),
            Self::Sistema => "Sistema todo (inclui tudo que toca no PC, inclusive a voz da call)".into(),
            Self::Nenhum => "Sem áudio".into(),
        }
    }

    pub fn chave(&self) -> (std::mem::Discriminant<Self>, &str) {
        let id = match self {
            Self::Programa { id, .. } => id,
            Self::Sistema | Self::Nenhum => "",
        };
        (std::mem::discriminant(self), id)
    }

    pub fn source(&self) -> Option<AudioSource> {
        match self {
            Self::Programa { id, .. } => Some(AudioSource::App(id.clone())),
            Self::Sistema => Some(AudioSource::System),
            Self::Nenhum => None,
        }
    }
}

/// Índice da fonte de vídeo de antes na lista nova: tela/janela por `id`, seletores por variante.
pub fn reachar_video(antes: &FonteVideo, novas: &[FonteVideo]) -> Option<usize> {
    novas.iter().position(|n| match (antes, n) {
        (FonteVideo::Tela { id: a, .. }, FonteVideo::Tela { id: b, .. }) | (FonteVideo::Janela { id: a, .. }, FonteVideo::Janela { id: b, .. }) => a == b,
        _ => antes == n,
    })
}

fn posicao_audio(antes: &FonteAudio, novas: &[FonteAudio]) -> Option<usize> {
    novas.iter().position(|n| match (antes, n) {
        (FonteAudio::Programa { id: a, .. }, FonteAudio::Programa { id: b, .. }) => a == b,
        _ => antes == n,
    })
}

/// Índice da fonte de áudio de antes na lista nova; se sumiu, o de `Nenhum`.
pub fn reachar_audio(antes: &FonteAudio, novas: &[FonteAudio]) -> usize {
    posicao_audio(antes, novas).or_else(|| novas.iter().position(|n| *n == FonteAudio::Nenhum)).unwrap_or(0)
}

/// Index of `fonte` in `lista`, putting it in if the list no longer has it.
pub fn fixar_video(lista: &mut Vec<FonteVideo>, fonte: FonteVideo) -> usize {
    reachar_video(&fonte, lista).unwrap_or_else(|| {
        lista.push(fonte);
        lista.len() - 1
    })
}

pub fn fixar_audio(lista: &mut Vec<FonteAudio>, fonte: FonteAudio) -> usize {
    posicao_audio(&fonte, lista).unwrap_or_else(|| {
        // Before "Sistema" and "Nenhum", which stay last.
        let i = lista.iter().position(|f| !matches!(f, FonteAudio::Programa { .. })).unwrap_or(lista.len());
        lista.insert(i, fonte);
        i
    })
}

/// A list read behind the person's back, `None` when the listing failed: what was chosen stays chosen, and listed
/// even once gone.
pub fn juntar_video(lista: &mut Vec<FonteVideo>, escolhida: &mut Option<usize>, nova: Option<Vec<FonteVideo>>) {
    let Some(mut nova) = nova.filter(|n| !n.is_empty()) else { return };
    *escolhida = match escolhida.and_then(|i| lista.get(i)) {
        Some(antes) => Some(fixar_video(&mut nova, antes.clone())),
        None => lista.is_empty().then_some(0),
    };
    *lista = nova;
}

/// The same for the sound, which is never dropped: a paused browser leaves the list and is still the choice.
pub fn juntar_audio(lista: &mut Vec<FonteAudio>, escolhida: &mut usize, nova: Option<Vec<FonteAudio>>) {
    let Some(mut nova) = nova else { return };
    let antes = lista.get(*escolhida).cloned().unwrap_or(FonteAudio::Nenhum);
    *escolhida = fixar_audio(&mut nova, antes);
    *lista = nova;
}

/// What `mensagem_erro` says of a window or screen that is gone.
pub(crate) const FONTE_SUMIU: &str = "A janela ou tela escolhida não existe mais. Atualize as listas e escolha outra.";

/// A broadcast's random name, `mkv-live-<hex>`, is the code's secret, and the library's errors print the path. The one
/// raw text that reaches the screen goes through here.
fn sem_segredo(texto: &str) -> String {
    let mut partes = texto.split("mkv-live-");
    let mut limpo = partes.next().unwrap_or_default().to_string();
    for parte in partes {
        limpo.push_str("mkv-live-…");
        limpo.push_str(parte.trim_start_matches(|c: char| c.is_ascii_hexdigit()));
    }
    limpo
}

/// The library gave up reopening a capture: the source may well be there still.
pub(crate) const CAPTURA_NAO_VOLTOU: &str = "A captura parou e não voltou. Transmita de novo.";

/// The person closed the system's screen picker: nothing went wrong.
pub(crate) const SELECAO_CANCELADA: &str = "Seleção de tela cancelada.";

pub(crate) const SEM_PIPEWIRE: &str = "O PipeWire não está rodando neste PC.";

/// The one error mapper: `e(x)` is for video, network and everything else that is not audio.
/// `{:#}` because n0-error's plain `Display` is only the outer message ("device failed").
pub(crate) fn e(x: impl std::fmt::Display) -> String {
    mensagem_erro(&format!("{x:#}"), false)
}

/// `e` for errors that come from the audio capture.
pub(crate) fn e_audio(x: impl std::fmt::Display) -> String {
    mensagem_erro(&format!("{x:#}"), true)
}

/// `audio` is true only for errors that come from the audio capture; the audio wordings
/// would be wrong for a video or viewer error that happens to share a word.
pub fn mensagem_erro(e: &str, audio: bool) -> String {
    let tem = |partes: &[&str]| partes.iter().any(|p| e.contains(p));
    let audio_diz = |partes: &[&str]| audio && tem(partes);
    let video_diz = |partes: &[&str]| !audio && tem(partes);
    let texto = if tem(&["Portal request was cancelled"]) {
        SELECAO_CANCELADA
    } else if video_diz(&["does not support window sharing"]) {
        "Este sistema não compartilha uma janela só. Use a opção \"Escolher tela\"."
    } else if video_diz(&["does not support screen sharing"]) {
        "Este sistema não compartilha a tela inteira. Use a opção \"Escolher janela\"."
    } else if audio_diz(&["is not running"]) {
        "O programa escolhido não está mais aberto."
    } else if audio_diz(&["program not running"]) || (audio_diz(&["application"]) && tem(&["exited"])) {
        "O programa do áudio foi fechado."
    } else if audio_diz(&["no audio from PipeWire"]) {
        "O programa não está tocando som. Toque algo nele e tente de novo."
    } else if audio_diz(&["needs WASAPI process loopback"]) {
        "Este Windows não deixa capturar o som. Transmita sem áudio."
    } else if audio_diz(&["Unsupported", "unsupported"]) {
        "Captura de áudio por programa não suportada aqui. Use \"Sistema todo\"."
    } else if video_diz(&["minimized"]) {
        "Abra a janela antes de transmitir: ela está minimizada."
    } else if video_diz(&["no frames from", "produced no frame", "before its first frame", "timed out starting screen capture", "did not deliver its first frame", "no capturable area"]) {
        "A janela não mostrou imagem. Se for um jogo em tela cheia exclusiva, use o modo janela sem bordas."
    } else if video_diz(&["did not reopen"]) {
        CAPTURA_NAO_VOLTOU
    } else if video_diz(&["no window with id", "no longer available", "no display", "no X11 display named", "X11 source:"])
        || video_diz(&["window closed"])
        || (video_diz(&["closed"]) && tem(&["window:", "display:"]))
    {
        FONTE_SUMIU
    } else if video_diz(&["portal frontend", "ServiceUnknown", "was not provided by any"]) {
        "Falta o portal de captura de tela neste PC (xdg-desktop-portal)."
    } else if audio_diz(&["no system audio from PipeWire within", "PipeWire did not answer within"]) {
        "O PipeWire deste PC não respondeu. Reinicie o PC e tente de novo."
    } else if tem(&["pipewire connect", "connect to PipeWire", "PipeWire disconnected"]) {
        SEM_PIPEWIRE
    } else if tem(&["permission denied", "Permission denied", "Access is denied", "NotAllowed"]) {
        "Sem permissão para capturar. Libere a captura para o MKV Live e tente de novo."
    } else if video_diz(&["create WGC window item"]) {
        // After the permission check: any other refusal is a window that closed since it was listed.
        FONTE_SUMIU
    } else if video_diz(&["requires Windows 10 2004"]) {
        "Este Windows é antigo demais para capturar a tela: atualize para o Windows 10 versão 2004 ou mais novo."
    } else if video_diz(&["no usable video encoder", "no encoder for"]) {
        "Nenhum codificador de vídeo funcionou neste PC. Atualize o driver da placa de vídeo."
    } else {
        return format!("Não deu certo. Detalhe técnico: {}", sem_segredo(e));
    };
    texto.into()
}

pub(crate) const CODIGO_INVALIDO: &str = "Código inválido. Confira se copiou o código inteiro.";

pub fn parse_codigo(s: &str) -> Result<iroh_live::BroadcastTicket, String> {
    if s.trim().is_empty() {
        return Err("Cole o código de quem está transmitindo.".into());
    }
    // Pasted from a chat: spaces, line breaks and invisible characters in the middle, talk around it.
    let s: String = s.chars().filter(char::is_ascii_graphic).collect();
    // The last one that parses: an older code quoted above the new one, or "ilv1:" mentioned in the talk, is not it.
    let minusculas = s.to_ascii_lowercase();
    let codigo = minusculas.rmatch_indices("ilv1:").find_map(|(inicio, _)| {
        let mut codigo = &s[inicio..];
        // What follows the random name is talk too.
        if let Some(i) = codigo.find("mkv-live-") {
            let hex = i + "mkv-live-".len();
            if codigo.get(hex..hex + 32).is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit())) {
                codigo = &codigo[..hex + 32];
            }
        }
        codigo.parse().ok()
    });
    codigo.ok_or_else(|| CODIGO_INVALIDO.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A menu's fresh list: what appeared shows up, what was chosen stays, a failed listing says nothing.
    #[test]
    fn releitura_do_menu() {
        let prog = |id: &str| FonteAudio::Programa { id: id.into(), nome: id.into() };
        let (jogo, nav) = (prog("jogo"), prog("navegador"));
        let fim = [FonteAudio::Sistema, FonteAudio::Nenhum];
        let mut audio = [vec![jogo.clone()], fim.to_vec()].concat();
        let mut a = 0;
        // The browser started playing and the chosen program stopped.
        juntar_audio(&mut audio, &mut a, Some([vec![nav.clone()], fim.to_vec()].concat()));
        assert_eq!(audio, [nav.clone(), jogo.clone(), FonteAudio::Sistema, FonteAudio::Nenhum]);
        assert_eq!(a, 1);
        juntar_audio(&mut audio, &mut a, None);
        assert_eq!((audio.len(), a), (4, 1));

        let tela = |id: &str| FonteVideo::Tela { id: id.into(), nome: id.into() };
        let mut video = vec![tela("1"), tela("2")];
        let mut v = Some(1);
        juntar_video(&mut video, &mut v, None);
        juntar_video(&mut video, &mut v, Some(vec![]));
        assert_eq!((video.clone(), v), (vec![tela("1"), tela("2")], Some(1)));
        juntar_video(&mut video, &mut v, Some(vec![tela("3"), tela("2")]));
        assert_eq!(v, Some(1));
        // Gone from the list, it stays chosen: only the full refresh, which says so, takes it away.
        juntar_video(&mut video, &mut v, Some(vec![tela("3")]));
        assert_eq!((video, v), (vec![tela("3"), tela("2")], Some(1)));
    }

    #[test]
    fn latencia_baixa() {
        assert!(LATENCIA.min == Some(Duration::from_millis(30)) && LATENCIA.max == Some(Duration::from_millis(150)));
    }

    #[test]
    fn audio_10ms() {
        let a = audio_encoding();
        assert_eq!(a.config.frame_duration, Duration::from_millis(10));
        assert_eq!(a.group_span, Duration::from_millis(20));
        // validate() is crate-private in the library; loopback_publica_e_assiste runs it via set_audio.
    }

    #[test]
    fn keyframe_2s() {
        for q in [Qualidade::Alta, Qualidade::Media] {
            let v = video_encoding(q, (1920, 1080));
            assert_eq!(v.renditions.len(), rendicoes(q, (1920, 1080)).len());
            for r in &v.renditions {
                assert_eq!(r.config.join, Duration::from_secs(2));
            }
        }
    }

    use iroh_live::layout::LiveLayout;
    use iroh_live::media::video::FrameRate;

    fn r(nome: &'static str, largura: u32, altura: u32, fps: u32, kbps: u64) -> Rendicao {
        Rendicao { nome, largura, altura, fps, kbps }
    }

    #[test]
    fn rendicoes_alta() {
        assert_eq!(rendicoes(Qualidade::Alta, (1920, 1080)), vec![r("1080p", 1920, 1080, 60, 10000), r("720p", 1280, 720, 60, 6000), r("480p", 854, 480, 40, 3000)]);
    }

    #[test]
    fn rendicoes_media() {
        assert_eq!(rendicoes(Qualidade::Media, (1920, 1080)), vec![r("720p", 1280, 720, 60, 6000), r("480p", 854, 480, 40, 3000)]);
    }

    /// name, width, height, fps of each rung for a source.
    fn degraus(q: Qualidade, fonte: (u32, u32)) -> Vec<(&'static str, u32, u32, u32)> {
        rendicoes(q, fonte).into_iter().map(|r| (r.nome, r.largura, r.altura, r.fps)).collect()
    }

    #[test]
    fn rendicoes_seguem_a_fonte() {
        use Qualidade::Alta;
        let tres = |a: (u32, u32), b: (u32, u32), c: (u32, u32)| vec![("1080p", a.0, a.1, 60), ("720p", b.0, b.1, 60), ("480p", c.0, c.1, 40)];
        assert_eq!(degraus(Alta, (1920, 1080)), tres((1920, 1080), (1280, 720), (854, 480)));
        assert_eq!(degraus(Alta, (3440, 1440)), tres((1920, 804), (1280, 536), (854, 358)));
        assert_eq!(degraus(Alta, (1366, 768)), tres((1366, 768), (1280, 720), (854, 480)));
        // Portrait: the box turns with the source.
        assert_eq!(degraus(Alta, (700, 1500)), tres((700, 1500), (598, 1280), (398, 854)));
        // Never upscaled, and every rung stays: two with the same picture still differ in rate.
        assert_eq!(degraus(Alta, (1280, 720)), tres((1280, 720), (1280, 720), (854, 480)));
        assert_eq!(degraus(Alta, (800, 600)), tres((800, 600), (800, 600), (640, 480)));
        assert_eq!(degraus(Alta, (200, 120)), tres((200, 120), (200, 120), (200, 120)));
        // Odd and degenerate sources still give even sides, at least 2, never larger.
        assert_eq!(degraus(Qualidade::Media, (801, 601))[0], ("720p", 800, 600, 60));
        assert_eq!(degraus(Qualidade::Media, (1, 1)), vec![("720p", 2, 2, 60), ("480p", 2, 2, 40)]);
    }

    #[test]
    fn nome_curto_tira_o_sufixo() {
        assert_eq!((nome_curto("1080p/1"), nome_curto("1080p"), nome_curto("")), ("1080p", "1080p", ""));
    }

    #[test]
    fn erros_em_portugues() {
        let video = |m: &str| mensagem_erro(m, false);
        let minimizada = "Abra a janela antes de transmitir: ela está minimizada.";
        assert_eq!(video("capture source unavailable: cannot start capture from a minimized or hidden window"), minimizada);
        let sumiu = "A janela ou tela escolhida não existe mais. Atualize as listas e escolha outra.";
        for m in ["window closed", "window:12 closed", "no window with id 12 (did it close?)", "the selected window is no longer available", "no display at index 3", "capture source unavailable: no X11 display named DP-1 (2 found)", "capture source unavailable: no display \\\\.\\DISPLAY9",
            // X11: the window was destroyed (`SourceUnavailable`), then the library gave up reopening it.
            "capture source unavailable: X11 source: BadWindow"] {
            assert_eq!(video(m), sumiu, "{m}");
        }
        assert_eq!(video("the capture ended and did not reopen in 5 attempts"), "A captura parou e não voltou. Transmita de novo.");
        let sem_imagem = "A janela não mostrou imagem. Se for um jogo em tela cheia exclusiva, use o modo janela sem bordas.";
        for m in ["no frames from window:1 within 5s", "the capture device opened but produced no frame within 10s", "the capture device closed before its first frame", "display:0 ended before its first frame", "timed out starting screen capture",
            "capture source unavailable: WGC did not deliver its first frame within 5 seconds", "capture source unavailable: WGC item has no capturable area"] {
            assert_eq!(video(m), sem_imagem, "{m}");
        }
        // The window closed between the list and the start: WGC answers with its own HRESULT text.
        assert_eq!(video("codec session ended: create WGC window item: The parameter is incorrect. (0x80070057)"), sumiu);
        assert_eq!(video("not supported on this platform: Windows.Graphics.Capture requires Windows 10 2004 (build 19041) or newer"),
            "Este Windows é antigo demais para capturar a tela: atualize para o Windows 10 versão 2004 ou mais novo.");
        let portal = "Falta o portal de captura de tela neste PC (xdg-desktop-portal).";
        assert_eq!(video("portal session: A portal frontend implementing `org.freedesktop.portal.ScreenCast` was not found"), portal);
        assert_eq!(video("screencast portal: ZBus Error: org.freedesktop.DBus.Error.ServiceUnknown: not provided"), portal);
        assert_eq!(video("not supported on this platform: The system portal does not support window sharing."),
            "Este sistema não compartilha uma janela só. Use a opção \"Escolher tela\".");
        assert_eq!(video("not supported on this platform: The system portal does not support screen sharing."),
            "Este sistema não compartilha a tela inteira. Use a opção \"Escolher janela\".");
        let pipewire = "O PipeWire não está rodando neste PC.";
        assert_eq!(video("pipewire connect: Creation failed"), pipewire);
        assert_eq!(video("PipeWire disconnected the capture"), pipewire);
        assert_eq!(mensagem_erro("audio capture: connect to PipeWire: Creation failed", true), pipewire);
        assert_eq!(mensagem_erro("audio capture: PipeWire disconnected the capture", true), pipewire);
        // The server takes the connection and says nothing.
        for m in ["audio capture: no system audio from PipeWire within 5s: is a PipeWire daemon running?", "audio capture: PipeWire did not answer within 3s"] {
            assert_eq!(mensagem_erro(m, true), "O PipeWire deste PC não respondeu. Reinicie o PC e tente de novo.", "{m}");
        }
        let permissao = "Sem permissão para capturar. Libere a captura para o MKV Live e tente de novo.";
        assert_eq!(video("capture permission denied: nope"), permissao);
        assert_eq!(video("create WGC window item: Access is denied. (0x80070005)"), permissao);
        let encoder = "Nenhum codificador de vídeo funcionou neste PC. Atualize o driver da placa de vídeo.";
        assert_eq!(video("no usable video encoder found (tried: vaapi, openh264)"), encoder);
        assert_eq!(video("encoder failed: no encoder for h264 is available in this build"), encoder);
        let sem_som = "Este Windows não deixa capturar o som. Transmita sem áudio.";
        for m in ["audio capture: application capture needs WASAPI process loopback: unsupported", "audio capture: system audio capture needs WASAPI process loopback: x"] {
            assert_eq!(mensagem_erro(m, true), sem_som, "{m}");
        }
    }

    #[test]
    fn sem_hw_forca_media() {
        use Qualidade::*;
        assert_eq!(qualidade_efetiva(Alta, false), (Media, Some("O app não conseguiu comprimir pela placa: usando qualidade Média.")));
        assert_eq!(qualidade_efetiva(Alta, true), (Alta, None));
        assert_eq!(qualidade_efetiva(Media, false), (Media, None));
    }

    #[test]
    fn audio_source() {
        let p = FonteAudio::Programa { id: "/usr/bin/x".into(), nome: "x".into() };
        assert_eq!(p.source(), Some(AudioSource::App("/usr/bin/x".into())));
        assert_eq!(FonteAudio::Sistema.source(), Some(AudioSource::System));
        assert_eq!(FonteAudio::Nenhum.source(), None);
    }

    #[test]
    fn rotulo_sistema_avisa_voz() {
        assert!(FonteAudio::Sistema.rotulo().contains("inclusive a voz da call"));
    }

    #[test]
    fn video_config_60fps() {
        let fontes = [
            FonteVideo::SeletorTela,
            FonteVideo::SeletorJanela,
            FonteVideo::Tela { id: "1".into(), nome: "T".into() },
            FonteVideo::Janela { id: "2".into(), nome: "J".into() },
        ];
        for f in &fontes {
            assert_eq!(f.config().framerate, Some(FrameRate::new(60, 1).unwrap()), "{f:?}");
        }
        #[cfg(target_os = "linux")]
        for f in &fontes[..2] {
            assert!(matches!(f.config().source, iroh_live::media::video::capture::Source::Portal(_)), "{f:?}");
        }
    }

    fn mensagem_erro_a(e: &str) -> String {
        mensagem_erro(e, true)
    }

    #[test]
    fn erro_de_video_nao_fala_de_audio() {
        assert!(!mensagem_erro("capture thread exited before negotiating a format", false).contains("áudio"));
        assert!(!mensagem_erro("unsupported codec", false).contains("áudio"));
    }

    #[test]
    fn erro_programa_do_audio_nao_toca() {
        assert_eq!(mensagem_erro("audio device: program not running", true), "O programa do áudio foi fechado.");
    }

    #[test]
    fn erro_programa_fechou() {
        let m = mensagem_erro_a("audio device: application \"/usr/bin/x\" is not running");
        assert!(m.contains("não está mais aberto"), "{m}");
    }

    #[test]
    fn erro_portal_cancelado() {
        // ashpd 0.13 Display for ResponseError::Cancelled, prefixed by moq-video's err().
        assert_eq!(mensagem_erro("portal start: Portal request was cancelled", false), "Seleção de tela cancelada.");
    }

    #[test]
    fn erro_desconhecido() {
        assert_eq!(mensagem_erro("xyz", true), "Não deu certo. Detalhe técnico: xyz");
        assert_eq!(mensagem_erro("connection lost", false), "Não deu certo. Detalhe técnico: connection lost");
    }

    /// The path's last segment is what lets a viewer in: a photo of the screen must not give it away.
    #[test]
    fn detalhe_tecnico_sem_o_segredo_do_codigo() {
        let segredo = "0123456789abcdef0123456789ABCDEF";
        let cru = format!("live/~/mkv-live-{segredo} could not be resolved; it may publish [live/~/mkv-live-{segredo}]");
        for audio in [false, true] {
            assert_eq!(
                mensagem_erro(&cru, audio),
                "Não deu certo. Detalhe técnico: live/~/mkv-live-… could not be resolved; it may publish [live/~/mkv-live-…]"
            );
        }
    }

    /// `Display` of these errors shows only "device failed": the cause is down the chain.
    #[test]
    fn erro_mostra_a_causa() {
        use iroh_live::media::Error;
        let causa = |m: &str| Error::device(std::io::Error::other(m.to_string()));
        assert_eq!(e(causa("Portal request was cancelled")), "Seleção de tela cancelada.");
        assert_eq!(e_audio(causa("audio device: application \"x\" is not running")), "O programa escolhido não está mais aberto.");
        // A helper thread that exits is not the captured program closing.
        assert_eq!(e_audio(causa("audio capture: loopback thread exited during setup")), "Não deu certo. Detalhe técnico: device failed: audio capture: loopback thread exited during setup");
    }

    #[test]
    fn codigo_com_espacos() {
        let id = iroh::SecretKey::generate().public();
        let codigo = LiveLayout::default().ticket(id, "mkv-live").unwrap().to_string();
        assert!(parse_codigo(&format!("  {codigo}\n")).is_ok());
    }

    #[test]
    fn codigo_com_quebra_no_meio() {
        let id = iroh::SecretKey::generate().public();
        let codigo = LiveLayout::default().ticket(id, "mkv-live").unwrap().to_string();
        let (a, b) = codigo.split_at(codigo.len() / 2);
        assert!(parse_codigo(&format!("{a}\n{b}")).is_ok());
        assert!(parse_codigo(&format!("{a} {b}")).is_ok());
    }

    #[test]
    fn erro_audio_fechou() {
        let m = mensagem_erro_a("audio capture: application \"x\" exited");
        assert_eq!(m, "O programa do áudio foi fechado.");
    }

    #[test]
    fn erro_audio_mudo() {
        let m = mensagem_erro_a("no audio from PipeWire after 5s");
        assert!(m.contains("não está tocando som"), "{m}");
    }

    /// Pasted from a chat: words, quotes and punctuation around the code.
    #[test]
    fn codigo_com_texto_em_volta() {
        let id = iroh::SecretKey::generate().public();
        let nome = "mkv-live-0123456789abcdef0123456789ABCDEF";
        let codigo = LiveLayout::default().ticket(id, nome).unwrap().to_string();
        let certo = parse_codigo(&codigo).unwrap();
        let (a, b) = codigo.split_at(codigo.len() - 10);
        for colado in [format!("entra aí: {codigo}"), format!("\"{codigo}\""), format!("{codigo}."), format!("ó o código → {codigo} ← é esse, vem çá"),
            format!("Código: {a}\n{b}, entra!"), codigo.replacen("ilv1:", "ILV1:", 1) + "."] {
            assert_eq!(parse_codigo(&colado), Ok(certo.clone()), "{colado}");
        }
        // Cut short: still the bad-code text, or a path the broadcaster refuses.
        for cortado in [&codigo[..codigo.len() / 2], "entra aí: ilv1:abc", "mkv-live-0123456789abcdef0123456789abcdef"] {
            assert_eq!(parse_codigo(cortado), Err(CODIGO_INVALIDO.to_string()), "{cortado}");
        }
        // Fewer than 32 hex before a multi-byte character: no slicing inside it.
        assert!(parse_codigo(&format!("ilv1:x/mkv-live-{}ç{}", "a".repeat(31), "a".repeat(5))).is_err());
    }

    /// An old code quoted before the new one, the word "ilv1:" in the talk, the invisible characters of a chat.
    #[test]
    fn vale_o_ultimo_codigo_que_presta() {
        let codigo = |hex: char| {
            let nome = format!("mkv-live-{}", hex.to_string().repeat(32));
            LiveLayout::default().ticket(iroh::SecretKey::generate().public(), &nome).unwrap().to_string()
        };
        let (velho, novo) = (codigo('1'), codigo('2'));
        let certo = parse_codigo(&novo).unwrap();
        let (a, b) = novo.split_at(20);
        for colado in [format!("o de ontem era {velho}, o de hoje é {novo}"), format!("o código ilv1: é esse: {novo}"),
            format!("{novo} (começa com ilv1:)"), format!("{a}\u{200b}{b}"), format!("\u{feff}{novo}\u{200e}")] {
            assert_eq!(parse_codigo(&colado), Ok(certo.clone()), "{colado}");
        }
        assert_eq!(parse_codigo("ilv1: ilv1:"), Err(CODIGO_INVALIDO.to_string()));
    }

    #[test]
    fn codigo_invalido() {
        assert_eq!(parse_codigo("abc").unwrap_err(), "Código inválido. Confira se copiou o código inteiro.");
    }

    #[test]
    fn codigo_vazio_pede_para_colar() {
        assert_eq!(parse_codigo("  \n").unwrap_err(), "Cole o código de quem está transmitindo.");
    }

    #[test]
    fn audio_sumiu_cai_em_sem_audio() {
        let antes = FonteAudio::Programa { id: "spotify".into(), nome: "Spotify".into() };
        let novas = [FonteAudio::Sistema, FonteAudio::Programa { id: "discord".into(), nome: "Discord".into() }, FonteAudio::Nenhum];
        assert_eq!(reachar_audio(&antes, &novas), 2);
        assert_eq!(reachar_audio(&FonteAudio::Sistema, &novas), 0);
    }

    #[test]
    fn video_sumiu_e_none() {
        let antes = FonteVideo::Janela { id: "1".into(), nome: "A".into() };
        let novas = [FonteVideo::SeletorTela, FonteVideo::Janela { id: "2".into(), nome: "B".into() }];
        assert_eq!(reachar_video(&antes, &novas), None);
        assert_eq!(reachar_video(&FonteVideo::SeletorTela, &novas), Some(0));
    }

    #[test]
    fn janela_renomeada_mantem_por_id() {
        let antes = FonteVideo::Janela { id: "1".into(), nome: "A".into() };
        let novas = [FonteVideo::SeletorTela, FonteVideo::Janela { id: "1".into(), nome: "A - novo titulo".into() }];
        assert_eq!(reachar_video(&antes, &novas), Some(1));
    }
}
