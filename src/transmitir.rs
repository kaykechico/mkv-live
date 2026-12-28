use crate::escolha::{CAPTURA_NAO_VOLTOU, FONTE_SUMIU, SEM_PIPEWIRE, FonteAudio, FonteVideo, Qualidade, Rendicao, audio_encoding, e, e_audio, nome_curto, rendicoes, video_encoding};
use iroh::{TransportAddr, Watcher, address_lookup::{PkarrPublisher, PkarrResolver}, protocol::Router};
use iroh_live::{
    Congestion, EndpointConfig, Node, NodeConfig,
    layout::LiveLayout,
    node::{Direction, Grant, policy::{self, PeerRequest, Rejection}},
    media::{
        AudioSource, LocalBroadcast, RenditionState, SlotState, VideoSource, audio,
        video::{self, encode},
    },
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    hash::Hash,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// A sound server, a window system or a video driver that hangs must not leave the screen loading for good.
const ESPERA_LISTA: Duration = Duration::from_secs(5);

async fn com_prazo<T, E>(lista: impl Future<Output = Result<Vec<T>, E>>) -> Option<Vec<T>> {
    tokio::time::timeout(ESPERA_LISTA, lista).await.ok()?.ok()
}

/// Two sources with the same label are told apart: by the program's file name, else by a number.
fn distinguir(mut itens: Vec<(&mut String, Option<String>)>) {
    let antes: Vec<String> = itens.iter().map(|(nome, _)| (**nome).clone()).collect();
    for (i, (nome, arquivo)) in itens.iter_mut().enumerate() {
        if let Some(a) = arquivo && antes.iter().filter(|n| **n == antes[i]).count() > 1 {
            nome.push_str(&format!(" ({a})"));
        }
    }
    let mut vistos = HashMap::new();
    for (nome, _) in itens {
        let vezes = vistos.entry(nome.clone()).or_insert(0);
        *vezes += 1;
        if *vezes > 1 {
            nome.push_str(&format!(" ({vezes})"));
        }
    }
}

/// The program's file name: a Linux id is `path<TAB>name`, or `prop:binary<TAB>name`.
fn executavel(id: &str) -> Option<String> {
    // Linux: an id that is neither a path nor `prop:` is a Flatpak's app id, and its last part names the program.
    if cfg!(target_os = "linux") && !id.starts_with('/') && !id.starts_with("prop:") {
        return id.rsplit('.').next().filter(|nome| !nome.is_empty()).map(str::to_string);
    }
    let caminho = id.strip_prefix("prop:").unwrap_or(id).split('\t').next()?;
    Some(std::path::Path::new(caminho).file_name()?.to_string_lossy().into_owned())
}

/// What every Electron program calls itself: the file name is what tells which it is.
const NOMES_DO_MOTOR: [&str; 2] = ["Chromium", "WEBRTC VoiceEngine"];

fn nomes_de_programas(a: &mut [FonteAudio]) {
    distinguir(
        a.iter_mut()
            .filter_map(|f| match f {
                FonteAudio::Programa { id, nome } => {
                    let mut arquivo = executavel(id);
                    if NOMES_DO_MOTOR.contains(&nome.as_str())
                        && let Some(a) = arquivo.take_if(|a| !a.eq_ignore_ascii_case(nome) && !a.eq_ignore_ascii_case(&format!("{nome}.exe")))
                    {
                        *nome = format!("{a} ({nome})");
                    }
                    Some((nome, arquivo))
                }
                _ => None,
            })
            .collect(),
    );
    // Renaming undid the library's order by name.
    a.sort_by_cached_key(|f| match f {
        FonteAudio::Programa { nome, .. } => nome.to_lowercase(),
        _ => String::new(),
    });
}

pub struct Fontes {
    pub video: Vec<FonteVideo>,
    pub audio: Vec<FonteAudio>,
    /// The audio list is not the real one: listing the programs failed or took too long.
    pub audio_falhou: bool,
    /// The same for the screens or the windows.
    pub video_falhou: bool,
}

/// A list that failed or ran out of time is empty, and `falhou` says so.
fn ou_falha<T>(lista: Option<Vec<T>>, falhou: &mut bool) -> Vec<T> {
    *falhou |= lista.is_none();
    lista.unwrap_or_default()
}

/// The size tells two screens apart better than their system names.
fn nome_tela(nome: &str, largura: u32, altura: u32) -> String {
    format!("{nome} ({largura}x{altura})")
}

/// `mkv-live-<32 hex>`, new for every broadcast: it is the path and also the token a viewer must present.
fn nome_novo() -> String {
    let bytes = iroh::SecretKey::generate().to_bytes();
    format!("mkv-live-{}", bytes[..16].iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Where the system's own picker chooses the screen or window.
fn wayland() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Listing errors become empty lists: the UI must always open.
pub async fn listar_fontes() -> Fontes {
    let (mut v, mut video_falhou) = (Vec::new(), false);
    if wayland() {
        v = vec![FonteVideo::SeletorTela, FonteVideo::SeletorJanela];
    } else {
        for d in ou_falha(com_prazo(video::capture::displays()).await, &mut video_falhou) {
            v.push(FonteVideo::Tela { id: d.id, nome: nome_tela(&d.name, d.width, d.height) });
        }
        for w in ou_falha(com_prazo(video::capture::windows()).await, &mut video_falhou) {
            v.push(FonteVideo::Janela { id: w.id, nome: format!("{}: {}", w.app, w.title) });
        }
    }
    let programas = com_prazo(audio::capture::apps()).await;
    let audio_falhou = programas.is_none();
    let mut a: Vec<FonteAudio> = programas
        .unwrap_or_default()
        .into_iter()
        .map(|p| FonteAudio::Programa { id: p.id, nome: p.name })
        .collect();
    nomes_de_programas(&mut a);
    distinguir(
        v.iter_mut()
            .filter_map(|f| match f {
                FonteVideo::Tela { nome, .. } | FonteVideo::Janela { nome, .. } => Some((nome, None)),
                _ => None,
            })
            .collect(),
    );
    a.push(FonteAudio::Sistema);
    a.push(FonteAudio::Nenhum);
    Fontes { video: v, audio: a, audio_falhou, video_falhou }
}

/// False on any probe error.
pub async fn hw_disponivel() -> bool {
    let mut c = encode::Config::new(1920, 1080, video::FrameRate::new(60, 1).expect("60 fps"));
    c.backend = encode::Backend::Hardware;
    c.codec = encode::Codec::H264;
    // In its own task: a driver that blocks without yielding would outlive a deadline on this one.
    let teste = tokio::spawn(async move { c.probe().await.is_ok() });
    tokio::time::timeout(ESPERA_LISTA, teste).await.is_ok_and(|r| r.unwrap_or(false))
}

pub struct Transmissao {
    pub codigo: String,
    router: Router,
    pub(crate) node: Node,
    broadcast: LocalBroadcast,
    /// The hardware probe passed, so compressing on the processor is a failure.
    hw: bool,
    q: Qualidade,
    /// Start of the current run without a home relay, `None` while one is connected.
    sem_relay_desde: Cell<Option<Instant>>,
    /// Rebuilds the ladder when the source changes size.
    tamanho: tokio::task::JoinHandle<()>,
    /// The rungs of the source's size now, kept by `tamanho`.
    degraus: Arc<Mutex<Vec<Rendicao>>>,
    /// Opens the sound again after it dies, `None` without sound.
    som: Option<tokio::task::JoinHandle<()>>,
    /// The sound's failure, kept while a new try is opening.
    falha_audio: RefCell<Option<String>>,
}

impl Drop for Transmissao {
    fn drop(&mut self) {
        self.parar_tarefas();
    }
}

/// How long the PC has slept since boot. Setting the system's time does not move it.
#[cfg(target_os = "linux")]
fn suspenso() -> Duration {
    let ler = |relogio| {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `t` is a valid place to write one timespec; a failed read leaves it at zero.
        unsafe { libc::clock_gettime(relogio, &mut t) };
        Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    };
    ler(libc::CLOCK_BOOTTIME).saturating_sub(ler(libc::CLOCK_MONOTONIC))
}

/// Elsewhere `Instant` counts the sleep itself.
#[cfg(not(target_os = "linux"))]
fn suspenso() -> Duration {
    Duration::ZERO
}

/// True once after a sleep of more than a second since `visto`, which then moves up to `agora`.
fn dormiu(visto: &mut Duration, agora: Duration) -> bool {
    let sim = agora.saturating_sub(*visto) > Duration::from_secs(1);
    if sim {
        *visto = agora;
    }
    sim
}

/// The library stretches a picture of another size into the rungs made at opening, so they follow the source.
async fn seguir_tamanho(broadcast: LocalBroadcast, video: VideoSource, q: Qualidade, degraus: Arc<Mutex<Vec<Rendicao>>>) {
    // Watching creates no demand: capture and encoders stay as they are.
    let quadros = video.observe();
    let mut dormido = suspenso();
    loop {
        // The capture only reopens once a new window size has held still, so the first one seen is final.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let Some(agora) = quadros.current().map(|f| (f.size().width, f.size().height)) else { continue };
        let novos = rendicoes(q, agora);
        // The picture's `Instant` stamps stop while the PC sleeps and keep their first mapping onto the broadcast clock,
        // which does not stop: without setting the video again it trails the sound by the time slept.
        let acordou = dormiu(&mut dormido, suspenso());
        if acordou || novos != *degraus.lock().expect("poisoned") {
            if let Err(err) = broadcast.set_video(video.clone(), video_encoding(q, agora)) {
                eprintln!("a imagem não foi refeita: {err:#}");
            }
            *degraus.lock().expect("poisoned") = novos;
        }
    }
}

/// How long the home relay has been down in a row; `desde` keeps the start of that run.
fn sem_relay_ha(desde: &Cell<Option<Instant>>, conectado: bool, agora: Instant) -> Duration {
    let inicio = (!conectado).then(|| desde.get().unwrap_or(agora));
    desde.set(inicio);
    inicio.map_or(Duration::ZERO, |i| agora.duration_since(i))
}

/// How often the sound is looked at, and the longest wait between two tries that fail.
const OLHAR_SOM: Duration = Duration::from_secs(3);
const ESPERA_SOM: Duration = Duration::from_secs(30);

/// The library leaves a dead sound `Failed` or `Ended` until the next `set_audio`, so a program that closed and came
/// back would stay silent. `volta` says whether there is anything to open again.
async fn religar_audio<F: Future<Output = bool>>(estado: impl Fn() -> SlotState, mut volta: impl FnMut() -> F, mut religar: impl FnMut()) {
    let (mut espera, mut proxima) = (OLHAR_SOM, tokio::time::Instant::now());
    loop {
        tokio::time::sleep(OLHAR_SOM).await;
        match estado() {
            SlotState::Running => (espera, proxima) = (OLHAR_SOM, tokio::time::Instant::now()),
            SlotState::Failed(_) | SlotState::Ended if tokio::time::Instant::now() >= proxima && volta().await => {
                religar();
                proxima = tokio::time::Instant::now() + espera;
                espera = (2 * espera).min(ESPERA_SOM);
            }
            _ => {}
        }
    }
}

/// "Sua": the watching strip shows it above someone else's live stream.
pub const TERMINOU: &str = "Sua transmissão terminou.";
/// Heads a failed start, so the watching strip tells it from the list alerts.
pub const NAO_COMECOU: &str = "Sua transmissão não começou.";

/// The ends that already say the chosen source is gone: on Wayland, and elsewhere.
pub const FIM_SEM_FONTE: [&str; 2] = [
    "Sua transmissão terminou: a janela fechou ou o sistema encerrou o compartilhamento.",
    "Sua transmissão terminou: a janela ou tela escolhida não existe mais.",
];

/// The picture is over for good: the whole broadcast ends, sound included, and this says why. `Failed` and `Ended`
/// are the last word of the library's video task: a capture that reopens does so behind its source, unseen here.
fn fim_do_video(video: &SlotState) -> Option<String> {
    let causa = match video {
        SlotState::Failed(err) => e(&**err),
        SlotState::Ended => return Some(TERMINOU.into()),
        _ => return None,
    };
    Some(match causa.as_str() {
        FONTE_SUMIU => FIM_SEM_FONTE[usize::from(!wayland())].into(),
        CAPTURA_NAO_VOLTOU => "Sua transmissão terminou: a captura parou e não voltou. Transmita de novo.".into(),
        _ => format!("{TERMINOU} {causa}"),
    })
}

/// What to say of a dead sound, whose last failure `som` keeps while a new try is `Starting`.
fn texto_falha(audio: &SlotState, som: &mut Option<String>) -> Option<String> {
    const TENTANDO: &str = "O áudio parou e o app está tentando de novo.";
    match audio {
        SlotState::Failed(err) => {
            let causa = e_audio(&**err);
            let fechado = ["O programa do áudio foi fechado.", "O programa escolhido não está mais aberto."];
            *som = Some(if fechado.contains(&causa.as_str()) {
                "O programa do áudio foi fechado. O som volta sozinho quando ele abrir de novo.".into()
            } else if causa == SEM_PIPEWIRE {
                // The sound was running, and the server may be back by now: the stored cause must not say it is not.
                "O som do PC reiniciou. Se ele não voltar, feche e abra o jogo ou programa que faz o som.".into()
            } else {
                format!("{TENTANDO} {causa}")
            });
        }
        SlotState::Ended => *som = Some(TENTANDO.into()),
        SlotState::Starting => {}
        SlotState::Off | SlotState::Running => *som = None,
    }
    som.clone()
}

/// Accepted sessions as people: `(peer, addresses, silent)`. A viewer that reconnected leaves its old session behind,
/// silent until it times out (~30 s), so a silent one does not count beside a live one from the same address.
// shortcut: two viewers behind one address, one silent for a moment, count as one, and a reconnect from another address
// counts twice, ask the viewer for an id if either shows.
// shortcut: with a still source and no sound every session can be silent, and a viewer that reconnects counts twice for
// ~30 s, the same id would tell.
fn contar<P: Eq + Hash>(sessoes: &[(P, Vec<IpAddr>, bool)]) -> usize {
    let substituida = |ips: &[IpAddr]| sessoes.iter().any(|(_, outros, muda)| !muda && ips.iter().any(|ip| outros.contains(ip)));
    sessoes.iter().filter(|(_, ips, muda)| !(*muda && substituida(ips))).map(|s| &s.0).collect::<HashSet<_>>().len()
}

fn avisos_de(renditions: &BTreeMap<String, RenditionState>, degraus: &[Rendicao], hw: bool, sem_relay: Duration) -> Vec<String> {
    let mut avisos = Vec::new();
    // Graphics cards refuse tiny pictures (NVIDIA up to 144, AMD under 128), and those weigh nothing on the processor.
    let minusculo = |nome: &str| degraus.iter().any(|d| d.nome == nome_curto(nome) && d.largura.min(d.altura) < 160);
    if hw && renditions.iter().any(|(nome, r)| !minusculo(nome) && matches!(r, RenditionState::Encoding { encoder } if encoder.contains("openh264"))) {
        avisos.push("A placa de vídeo falhou: o processador está comprimindo o vídeo e o jogo pode ficar lento. Para voltar ao normal, clique em Parar e transmita de novo.".to_string());
    }
    for (nome, estado) in renditions {
        let nome = nome_curto(nome);
        // Only the picture's rungs ("720p"): a dead audio is `falha`'s to tell.
        if nome.ends_with('p') && matches!(estado, RenditionState::Failed(_)) {
            avisos.push(format!("A qualidade {nome} parou de funcionar. Para ela voltar, clique em Parar e transmita de novo."));
        }
    }
    if sem_relay > Duration::from_secs(5) {
        avisos.push("Sem internet: ninguém novo consegue entrar.".to_string());
    }
    avisos
}

/// The sound and the id of the program to wait for if it dies, `None` without sound. The library opens the capture only
/// once it is on air, so a program that cannot be captured shows in `falha`, not here.
pub async fn abrir_audio(a: FonteAudio) -> Result<Option<(AudioSource, Option<String>)>, String> {
    let Some(source) = a.source() else { return Ok(None) };
    let mut c = audio::capture::Config::default();
    c.source = source;
    let fonte = AudioSource::microphone(c).await.map_err(e_audio)?;
    let programa = match a {
        FonteAudio::Programa { id, .. } => Some(id),
        _ => None,
    };
    Ok(Some((fonte, programa)))
}

pub async fn abrir_video(v: FonteVideo) -> Result<VideoSource, String> {
    VideoSource::capture(v.config()).await.map_err(e)
}

/// A source ready to take the place of the one on air.
pub enum Troca {
    Video(VideoSource),
    Audio(Option<(AudioSource, Option<String>)>),
}

pub async fn iniciar(v: FonteVideo, a: FonteAudio, q: Qualidade, hw: bool) -> Result<Transmissao, String> {
    let audio = abrir_audio(a).await?;
    let video = abrir_video(v).await?;
    let mut t = publicar(video, audio.as_ref().map(|(fonte, _)| fonte.clone()), q, hw).await?;
    if let Some((fonte, programa)) = audio {
        t.vigiar_audio(fonte, programa);
    }
    Ok(t)
}

/// The endpoint both sides of the app bind. An id is looked up only in n0's pkarr server, over HTTPS: whoever has
/// the id is given every address of the host on connecting, before the token is asked for. So it must not go out in a
/// plain DNS query (iroh's preset) or to the local network (mDNS). Older builds publish and resolve there too.
pub(crate) fn ponto() -> iroh::endpoint::Builder {
    let b = EndpointConfig::default()
        .apply(iroh::endpoint::Builder::empty())
        .clear_address_lookup()
        .address_lookup(PkarrPublisher::n0_dns())
        .address_lookup(PkarrResolver::n0_dns());
    // Tests find each other here, by direct address.
    #[cfg(test)]
    let b = b.address_lookup(vizinhos());
    b
}

#[cfg(test)]
pub(crate) fn vizinhos() -> iroh::address_lookup::memory::MemoryLookup {
    static V: std::sync::LazyLock<iroh::address_lookup::memory::MemoryLookup> = std::sync::LazyLock::new(Default::default);
    V.clone()
}

/// Tells the tests' endpoints where `ep` listens on loopback.
#[cfg(test)]
fn apresentar(ep: &iroh::Endpoint) {
    let locais = ep.bound_sockets().into_iter().map(|mut a| {
        if a.ip().is_unspecified() {
            a.set_ip(if a.is_ipv4() { std::net::Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
        }
        TransportAddr::Ip(a)
    });
    vizinhos().add_endpoint_info(iroh::EndpointAddr::from_parts(ep.id(), locais));
}

/// Publishes already-opened sources; the loopback tests feed it `VideoSource::test_pattern` and `AudioSource::tone`.
pub(crate) async fn publicar(
    video: VideoSource,
    audio: Option<AudioSource>,
    q: Qualidade,
    hw: bool,
) -> Result<Transmissao, String> {
    let layout = LiveLayout::default();
    let nome = nome_novo();
    // Admission, not the name alone, keeps strangers out: a connected peer could list the path.
    let senha = nome.clone();
    // The code is to watch: its holder is granted no path to publish.
    let config = NodeConfig::default()
        .with_policy(policy::from_fn(move |r: &PeerRequest| match r.token() {
            Some(t) if t == senha => Ok(Grant::subscribe_only().into()),
            _ => Err(Rejection::new("wrong token")),
        }))
        .with_layout(layout.clone());
    // CUBIC, not noq's BBR3: on jittery Wi-Fi BBR3 stalled up to 14 of 46 s, CUBIC 0 to 4.
    let ep = ponto()
        .transport_config(Congestion::Cubic.transport_config())
        .bind()
        .await
        .map_err(e)?;
    #[cfg(test)]
    apresentar(&ep);
    let node = Node::new(ep.clone(), config);
    let router = node.mount(Router::builder(ep)).spawn();
    let broadcast: LocalBroadcast = layout.publish(&node, &nome).map_err(e)?;
    let aberto = video.format().size;
    let aberto = (aberto.width, aberto.height);
    broadcast.set_video(video.clone(), video_encoding(q, aberto)).map_err(e)?;
    if let Some(a) = audio {
        broadcast.set_audio(a, audio_encoding()).map_err(e)?;
    }
    let codigo = layout.ticket(node.id(), &nome).map_err(e)?.to_string();
    let degraus = Arc::new(Mutex::new(rendicoes(q, aberto)));
    let tamanho = tokio::spawn(seguir_tamanho(broadcast.clone(), video, q, degraus.clone()));
    // No relay yet counts from here.
    let sem_relay_desde = Cell::new(Some(Instant::now()));
    Ok(Transmissao { codigo, router, node, broadcast, hw, q, sem_relay_desde, tamanho, degraus, som: None, falha_audio: RefCell::default() })
}

impl Transmissao {
    /// Sets `fonte` again whenever it dies. A captured `programa` (its id) is only tried once it is listed again.
    // shortcut: a program whose id changes with each launch (an AppImage) is not found again, match by name if reported.
    fn vigiar_audio(&mut self, fonte: AudioSource, programa: Option<String>) {
        let (broadcast, status) = (self.broadcast.clone(), self.broadcast.status());
        self.som = Some(tokio::spawn(religar_audio(
            move || status.borrow().audio.clone(),
            move || {
                let programa = programa.clone();
                async move {
                    let Some(id) = programa else { return true };
                    com_prazo(audio::capture::apps()).await.is_some_and(|abertos| abertos.iter().any(|p| p.id == id))
                }
            },
            move || {
                if let Err(err) = broadcast.set_audio(fonte.clone(), audio_encoding()) {
                    eprintln!("o áudio não voltou: {err:#}");
                }
            },
        )));
    }

    /// Puts an open source on air in place of the current one. The viewers stay.
    pub async fn trocar(&mut self, t: Troca) -> Result<(), String> {
        match t {
            Troca::Video(novo) => {
                // Awaited: the old size watch could otherwise set the old source again after the new one.
                self.tamanho.abort();
                let _ = (&mut self.tamanho).await;
                let tamanho = novo.format().size;
                let tamanho = (tamanho.width, tamanho.height);
                let posto = self.broadcast.set_video(novo, video_encoding(self.q, tamanho)).map_err(e);
                if posto.is_ok() {
                    *self.degraus.lock().expect("poisoned") = rendicoes(self.q, tamanho);
                }
                // Whatever is on air now is watched: the old source, if the new one was refused.
                if let Some(fonte) = self.broadcast.video_source() {
                    self.tamanho = tokio::spawn(seguir_tamanho(self.broadcast.clone(), fonte, self.q, self.degraus.clone()));
                }
                posto
            }
            Troca::Audio(novo) => {
                // Awaited, for the same reason: it could set the old sound again.
                if let Some(som) = self.som.take() {
                    som.abort();
                    let _ = som.await;
                }
                *self.falha_audio.get_mut() = None;
                match novo {
                    Some((fonte, programa)) => {
                        self.broadcast.set_audio(fonte.clone(), audio_encoding()).map_err(e)?;
                        self.vigiar_audio(fonte, programa);
                    }
                    None => self.broadcast.clear_audio(),
                }
                Ok(())
            }
        }
    }

    fn parar_tarefas(&self) {
        self.tamanho.abort();
        if let Some(som) = &self.som {
            som.abort();
        }
    }

    /// The sound died while the broadcast is still up. A dead picture ends it instead (`fim_do_video`).
    pub fn falha(&self) -> Option<String> {
        texto_falha(&self.broadcast.status().borrow().audio, &mut self.falha_audio.borrow_mut())
    }

    /// Why the broadcast has to end now, when the picture is over.
    pub fn fim_do_video(&self) -> Option<String> {
        fim_do_video(&self.broadcast.status().borrow().video)
    }

    /// What is wrong right now while the broadcast stays up.
    pub fn avisos(&self) -> Vec<String> {
        let conectado = self.node.endpoint().home_relay_status().get().iter().any(|r| r.is_connected());
        // shortcut: the run is measured between calls (`App::poll` makes one a second), watch the relay in a task if that changes.
        let sem_relay = sem_relay_ha(&self.sem_relay_desde, conectado, Instant::now());
        avisos_de(&self.broadcast.status().borrow().renditions, &self.degraus.lock().expect("poisoned"), self.hw, sem_relay)
    }

    /// Viewers connected now.
    pub fn assistindo(&self) -> usize {
        let sessoes = self.node.sessions().get();
        let aceitas: Vec<_> = sessoes
            .iter()
            .filter(|s| s.direction() == Direction::Accepted)
            .map(|s| {
                let ip = |p: &iroh_live::node::NetworkPath| match &p.remote {
                    TransportAddr::Ip(a) => Some(a.ip().to_canonical()),
                    _ => None,
                };
                (s.peer(), s.network_paths().iter().filter_map(ip).collect(), s.sample().throughput == Some(0))
            })
            .collect();
        contar(&aceitas)
    }

    pub async fn parar(self) {
        self.parar_tarefas();
        self.broadcast.close();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.broadcast.closed()).await;
        let _ = self.router.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The picture is anchored again once for each sleep, and never for the two clocks being read a moment apart.
    #[test]
    fn so_um_cochilo_novo_reancora() {
        let ms = Duration::from_millis;
        // The PC had slept 10 s before the broadcast began: that is not news.
        let mut visto = ms(10_000);
        assert!(!dormiu(&mut visto, ms(10_000)));
        assert!(!dormiu(&mut visto, ms(10_999)));
        assert!(dormiu(&mut visto, ms(70_000)));
        assert!(!dormiu(&mut visto, ms(70_000)));
        assert!(dormiu(&mut visto, ms(71_500)));
    }

    fn falhou(m: &str) -> SlotState {
        SlotState::Failed(std::sync::Arc::new(iroh_live::media::Error::device(std::io::Error::other(m.to_string()))).into())
    }

    #[test]
    fn falha_em_texto_de_gente() {
        use SlotState::{Ended, Off, Running, Starting};
        let mut antes = None;
        let mut som = |a: SlotState| texto_falha(&a, &mut antes);
        let fechado = Some("O programa do áudio foi fechado. O som volta sozinho quando ele abrir de novo.".to_string());
        assert_eq!(som(Starting), None, "a transmissão começando não é falha");
        for m in ["application \"x\" exited", "the captured application exited", "application \"x\" is not running", "application \"x\": program not running"] {
            assert_eq!(som(falhou(m)), fechado, "{m}");
        }
        // Each new try goes through `Starting`: the message stays until the sound is back.
        assert_eq!(som(Starting), fechado);
        assert_eq!(som(Running), None);
        assert_eq!(som(Starting), None);
        // The sound server went down under a broadcast that had sound: by now it may well be back.
        let reiniciou = Some("O som do PC reiniciou. Se ele não voltar, feche e abra o jogo ou programa que faz o som.".to_string());
        assert_eq!(som(falhou("audio capture: PipeWire disconnected the capture")), reiniciou);
        assert_eq!(som(falhou("audio capture: connect to PipeWire: Creation failed")), reiniciou);
        assert_eq!(som(Starting), reiniciou);
        let parou = Some("O áudio parou e o app está tentando de novo.".to_string());
        assert_eq!(som(Ended), parou);
        assert_eq!(som(Starting), parou);
        assert_eq!(som(Off), None);
    }

    /// Every way the picture can be over ends the broadcast; a slot still opening or running does not.
    #[test]
    fn fim_do_video_diz_por_que() {
        use SlotState::{Ended, Off, Running, Starting};
        for vivo in [Off, Starting, Running] {
            assert_eq!(fim_do_video(&vivo), None, "{vivo:?}");
        }
        let fim = |m: &str| fim_do_video(&falhou(m)).unwrap();
        assert!(fim("window:12 closed").starts_with("Sua transmissão terminou: a janela "));
        // The window may well be there still: the library only gave up reopening it.
        assert_eq!(fim("the capture ended and did not reopen in 5 attempts"), "Sua transmissão terminou: a captura parou e não voltou. Transmita de novo.");
        assert_eq!(fim("cannot start capture from a minimized or hidden window"), "Sua transmissão terminou. Abra a janela antes de transmitir: ela está minimizada.");
        assert_eq!(fim_do_video(&Ended).as_deref(), Some("Sua transmissão terminou."));
    }

    /// Retries at once, then twice as far apart up to 30 s, and at once again after the sound came back.
    #[tokio::test(start_paused = true)]
    async fn som_morto_e_religado() {
        use std::{rc::Rc, cell::RefCell};
        let t0 = tokio::time::Instant::now();
        let agora = move || t0.elapsed().as_secs();
        let (volta_em, religou) = (20, Rc::new(RefCell::new(Vec::new())));
        let anotar = religou.clone();
        let religar = religar_audio(
            // Dies for good until 200 s, works to 220 s, then the source ends.
            move || match agora() {
                0..200 => falhou("x"),
                200..220 => SlotState::Running,
                _ => SlotState::Ended,
            },
            // The program is back only after `volta_em`.
            move || std::future::ready(agora() >= volta_em),
            move || anotar.borrow_mut().push(agora()),
        );
        let _ = tokio::time::timeout(Duration::from_secs(230), religar).await;
        assert_eq!(*religou.borrow(), [21, 24, 30, 42, 66, 96, 126, 156, 186, 222, 225]);
    }

    #[test]
    fn avisos_de_degrau_minusculo_no_processador_nao_contam() {
        let r: BTreeMap<String, RenditionState> = [("480p/1".into(), RenditionState::Encoding { encoder: "openh264".into() }), ("720p".into(), RenditionState::Encoding { encoder: "vaapi".into() })].into();
        assert!(avisos_de(&r, &rendicoes(Qualidade::Media, (1600, 250)), true, Duration::ZERO).is_empty());
        assert_eq!(avisos_de(&r, &rendicoes(Qualidade::Media, (1920, 1080)), true, Duration::ZERO).len(), 1);
    }

    #[test]
    fn quem_reconectou_conta_uma_vez() {
        let ip = |n: u8| vec![std::net::IpAddr::from([10, 0, 0, n])];
        assert_eq!(contar::<u8>(&[]), 0);
        // The session left behind is silent, beside the new one from the same address.
        assert_eq!(contar(&[(1, ip(1), true), (2, ip(1), false)]), 1);
        assert_eq!(contar(&[(1, ip(1), false), (2, ip(1), false)]), 2, "dois na mesma casa");
        assert_eq!(contar(&[(1, ip(1), true), (2, ip(2), false)]), 2);
        // A still source: everybody is silent.
        assert_eq!(contar(&[(1, ip(1), true), (2, ip(1), true)]), 2);
        assert_eq!(contar(&[(1, ip(1), false), (1, ip(2), false)]), 1, "o mesmo par");
        // A relayed link has no address to compare.
        assert_eq!(contar(&[(1, vec![], true), (2, vec![], false)]), 2);
    }

    #[test]
    fn nome_de_tela_com_tamanho() {
        assert_eq!(nome_tela("DISPLAY1", 2560, 1440), "DISPLAY1 (2560x1440)");
        assert_eq!(nome_tela("DP-1", 1920, 1080), "DP-1 (1920x1080)");
    }

    #[test]
    fn lista_que_falhou_e_avisada() {
        let mut falhou = false;
        assert_eq!(ou_falha(Some(vec![1]), &mut falhou), [1]);
        assert!(!falhou);
        assert!(ou_falha::<u8>(None, &mut falhou).is_empty());
        assert_eq!(ou_falha(Some(vec![2]), &mut falhou), [2]);
        assert!(falhou, "uma que veio depois não apaga a falha");
    }

    /// A Flatpak's id is its app id, not a path: its last part names it.
    #[cfg(target_os = "linux")]
    #[test]
    fn programa_em_flatpak_pelo_ultimo_pedaco() {
        let mut a = [FonteAudio::Programa { id: "com.slack.Slack".into(), nome: "Chromium".into() }];
        nomes_de_programas(&mut a);
        assert!(matches!(&a[0], FonteAudio::Programa { nome, .. } if nome == "Slack (Chromium)"), "{a:?}");
    }

    /// The whole way round on a real PipeWire, with a `pw-cat` that plays silence as the captured program.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de PipeWire"]
    async fn som_do_programa_volta_quando_ele_reabre() {
        let tocar_silencio = || {
            tokio::process::Command::new("pw-cat")
                .args(["--playback", "--raw", "--format", "f32", "--rate", "48000", "--channels", "2", "/dev/zero"])
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        async fn esperar(t: &Transmissao, o_que: &str, pronto: impl Fn(&SlotState) -> bool) {
            for _ in 0..200 {
                if pronto(&t.broadcast.status().borrow().audio) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            panic!("{o_que}: {:?}", t.broadcast.status().borrow().audio);
        }
        let mut programa = tocar_silencio();
        let mut achado = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            achado = com_prazo(audio::capture::apps()).await.unwrap().into_iter().find(|p| p.id.contains("pw-cat"));
            if achado.is_some() {
                break;
            }
        }
        let id = achado.expect("pw-cat não listado").id;
        let mut c = audio::capture::Config::default();
        c.source = FonteAudio::Programa { id: id.clone(), nome: "pw-cat".into() }.source().unwrap();
        let fonte = AudioSource::microphone(c).await.unwrap();
        let video = VideoSource::test_pattern(iroh_live::media::video::Size::new(640, 360), video::FrameRate::new(60, 1).unwrap()).unwrap();
        let mut t = publicar(video, Some(fonte.clone()), Qualidade::Media, false).await.unwrap();
        t.vigiar_audio(fonte, Some(id));
        esperar(&t, "não começou", |s| *s == SlotState::Running).await;
        assert_eq!(t.falha(), None);
        for volta in 1..=2 {
            programa.kill().await.unwrap();
            esperar(&t, "não parou", |s| matches!(s, SlotState::Failed(_) | SlotState::Ended)).await;
            let aviso = t.falha().unwrap();
            assert_eq!(aviso, "O programa do áudio foi fechado. O som volta sozinho quando ele abrir de novo.");
            // Closed: nothing to try again, and the message holds.
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_eq!(t.falha(), Some(aviso));
            programa = tocar_silencio();
            esperar(&t, "não voltou", |s| *s == SlotState::Running).await;
            assert_eq!(t.falha(), None, "volta {volta}");
        }
        t.parar().await;
    }

    /// The sources change under a viewer who stays on the same session.
    #[tokio::test(flavor = "multi_thread")]
    async fn troca_de_fontes_com_gente_assistindo() {
        use iroh_live::{ConnectOptions, media::{AudioMode, PlayerConfig, SubscriptionExt}};
        let padrao = |l, a, fps| VideoSource::test_pattern(video::Size::new(l, a), video::FrameRate::new(fps, 1).unwrap()).unwrap();
        let tom = |hz| Some((AudioSource::tone(hz, audio::Layout::Stereo).unwrap(), None));
        let mut t = publicar(padrao(1280, 720, 60), None, Qualidade::Media, false).await.unwrap();
        // The viewer joins a broadcast without sound.
        let ticket = crate::escolha::parse_codigo(&t.codigo).unwrap();
        let senha = ticket.path().as_str().rsplit('/').next().unwrap().parse().unwrap();
        let node = Node::new(ponto().bind().await.unwrap(), LiveLayout::default().config());
        node.connect_with(ticket.peer(), ConnectOptions::default().with_token(senha)).await.unwrap();
        let sub = node.subscribe_ticket(&ticket).await.unwrap();
        let remote = sub.remote_broadcast();
        remote.catalog_within(Duration::from_secs(10)).await.unwrap();
        // Decoded, never played.
        let player = remote.play(PlayerConfig::default().with_audio(AudioMode::Decode)).unwrap();
        let prazo = Duration::from_secs(15);
        let mut quadros = player.video_frames();
        macro_rules! imagem {
            ($l:expr, $a:expr) => {
                tokio::time::timeout(prazo, async {
                    loop {
                        let q = quadros.next().await.expect("o player fechou");
                        if (q.size().width, q.size().height) == ($l, $a) {
                            break;
                        }
                    }
                })
                .await
                .expect(concat!("sem imagem ", $l, "x", $a))
            };
        }
        // Sound whose zero crossings say which of the two tones it is.
        let ouvir = |agudo: bool| {
            let mut som = player.audio_frames();
            async move {
                tokio::time::timeout(prazo, async {
                    loop {
                        let q = som.next().await.expect("o player fechou");
                        let um_canal: Vec<f32> = q.samples.iter().step_by(2).copied().collect();
                        let cruzou = um_canal.windows(2).filter(|p| (p[0] < 0.0) != (p[1] < 0.0)).count();
                        let forte = um_canal.iter().any(|s| s.abs() > 0.05);
                        // 440 Hz crosses 0.02 times a sample, 1760 Hz 0.07.
                        if forte && (cruzou * 25 > um_canal.len()) == agudo {
                            break;
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("sem o tom, agudo={agudo}"));
            }
        };
        let no_catalogo = |quer: bool| {
            let catalogo = remote.catalog();
            async move {
                tokio::time::timeout(prazo, async {
                    while catalogo.borrow().as_ref().is_some_and(|c| c.audio.renditions.is_empty()) == quer {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("som no catálogo: {quer} não chegou"));
            }
        };
        imagem!(1280, 720);

        t.trocar(Troca::Video(padrao(640, 480, 60))).await.unwrap();
        assert_eq!(t.fim_do_video(), None);
        imagem!(640, 480);

        for _ in 0..2 {
            t.trocar(Troca::Audio(tom(440.0))).await.unwrap();
            assert_eq!(t.falha(), None);
            no_catalogo(true).await;
            ouvir(false).await;
            // One sound straight over another, in a track of the same name.
            t.trocar(Troca::Audio(tom(1760.0))).await.unwrap();
            ouvir(true).await;
            assert_eq!(t.falha(), None);
            t.trocar(Troca::Audio(None)).await.unwrap();
            assert_eq!(t.falha(), None);
            no_catalogo(false).await;
        }

        // A source the ladder cannot be made from: the one on air stays, and is still followed.
        assert!(t.trocar(Troca::Video(padrao(1280, 720, 30))).await.is_err());
        assert!(!t.tamanho.is_finished());

        // Longer than the size watch's period, three times: the retired source does not come back.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let no_ar = t.broadcast.video_source().unwrap().format().size;
        assert_eq!((no_ar.width, no_ar.height), (640, 480));
        imagem!(640, 480);
        assert_eq!(t.fim_do_video(), None);
        drop(player);
        node.shutdown().await;
        t.parar().await;
    }

    /// Noise at 60 fps, so the encoder spends the rate it was given.
    fn fonte_com_ruido() -> VideoSource {
        use iroh_live::media::{VideoFormat, video::{Frame, I420, Size, Surface}};
        let size = Size::new(854, 480);
        let formato = VideoFormat { size, rate: video::FrameRate::new(60, 1).unwrap() };
        VideoSource::spawn("ruido", formato, move |quadros| {
            let mut x = 1u32;
            let ruido: Vec<Vec<u8>> = (0..8)
                .map(|_| {
                    (0..854 * 480 * 3 / 2)
                        .map(|i| {
                            x ^= x << 13;
                            x ^= x >> 17;
                            x ^= x << 5;
                            // Luma only, milder: full noise makes OpenH264 skip to hold the rate.
                            if i < 854 * 480 { 96 + (x % 32) as u8 } else { 128 }
                        })
                        .collect()
                })
                .collect();
            let t0 = Instant::now();
            for n in 0u64.. {
                let passo = Duration::from_micros(n * 16_667);
                std::thread::sleep(passo.saturating_sub(t0.elapsed()));
                let ts = iroh_live::moq_net::Timestamp::from_micros(passo.as_micros() as u64).unwrap();
                let imagem = Surface::I420(I420::new(size, ruido[(n % 8) as usize].clone()).unwrap());
                if quadros.push(Frame::new(ts, imagem)).is_err() {
                    break;
                }
            }
            Ok(())
        })
        .unwrap()
    }

    /// What the smallest rung really sends: 30 fps, about 2250 kbps, a keyframe every 2 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn o_480p_tem_chave_a_cada_2_s() {
        let t = publicar(fonte_com_ruido(), None, Qualidade::Media, false).await.unwrap();
        let sessao = crate::assistir::conectar(&t.codigo, 100).await.unwrap();
        let mut tempos = t.broadcast.video_timings();
        for _ in 0..50 {
            sessao.escolher_rendicao(Some("480p".into()));
            if sessao.rendicao_atual().as_deref() == Some("480p") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(sessao.rendicao_atual().as_deref(), Some("480p"));
        // (µs, bytes, keyframe) of 9 s of what the rung encodes, after 2 s to settle.
        let mut quadros = Vec::new();
        let inicio = tokio::time::Instant::now();
        while let Ok(Some(q)) = tokio::time::timeout_at(inicio + Duration::from_secs(11), tempos.next()).await {
            if nome_curto(&q.rendition) == "480p" && inicio.elapsed() > Duration::from_secs(2) {
                quadros.push((q.timestamp.as_micros().unwrap() as u64, q.encoded_bytes, q.keyframe));
            }
        }
        let segundos = (quadros[quadros.len() - 1].0 - quadros[0].0) as f64 / 1e6;
        let fps = (quadros.len() - 1) as f64 / segundos;
        let kbps = quadros.iter().skip(1).map(|q| q.1).sum::<u64>() as f64 * 8.0 / 1000.0 / segundos;
        let chaves: Vec<_> = quadros.iter().filter(|q| q.2).map(|q| q.0).collect();
        let entre: Vec<_> = chaves.windows(2).map(|c| (c[1] - c[0]) as f64 / 1e6).collect();
        eprintln!("480p: {fps:.1} fps, {kbps:.0} kbps, chaves a cada {entre:?} s");
        assert!((28.0..31.0).contains(&fps), "{fps}");
        assert!((1650.0..2850.0).contains(&kbps), "{kbps}");
        assert!(entre.len() >= 3 && entre.iter().all(|s| (1.9..2.1).contains(s)), "{entre:?}");
        t.parar().await;
        sessao.fechar().await;
    }

    #[test]
    fn avisos_so_do_que_vale_agora() {
        let ok = |enc: &str| RenditionState::Encoding { encoder: enc.into() };
        let falhou = || RenditionState::Failed(std::sync::Arc::new(iroh_live::media::Error::catalog_msg("x")).into());
        let r: BTreeMap<String, RenditionState> = [("1080p/1".into(), ok("vaapi")), ("720p".into(), ok("vaapi"))].into();
        let (seg, placa) = (Duration::from_secs(1), "A placa de vídeo falhou: o processador está comprimindo o vídeo e o jogo pode ficar lento. Para voltar ao normal, clique em Parar e transmita de novo.");
        let z = Duration::ZERO;
        let degraus = rendicoes(Qualidade::Alta, (1920, 1080));
        let avisos_de = |r: &BTreeMap<String, RenditionState>, hw, sem_relay| avisos_de(r, &degraus, hw, sem_relay);
        assert!(avisos_de(&r, true, z).is_empty());
        let cpu: BTreeMap<String, RenditionState> = [("1080p".into(), ok("openh264")), ("720p".into(), ok("openh264"))].into();
        assert_eq!(avisos_de(&cpu, true, z), vec![placa]);
        assert!(avisos_de(&cpu, false, z).is_empty(), "sem placa desde o começo não é falha");
        let quebrou: BTreeMap<String, RenditionState> = [("1080p/1".into(), falhou()), ("audio".into(), falhou())].into();
        assert_eq!(avisos_de(&quebrou, true, z), vec!["A qualidade 1080p parou de funcionar. Para ela voltar, clique em Parar e transmita de novo."]);
        let rede = "Sem internet: ninguém novo consegue entrar.";
        assert!(avisos_de(&r, true, seg * 5).is_empty());
        assert_eq!(avisos_de(&r, true, seg * 6), vec![rede]);
    }

    #[test]
    fn so_relay_fora_em_seguida_conta() {
        let (t0, seg) = (Instant::now(), Duration::from_secs(1));
        let desde = Cell::new(Some(t0));
        assert_eq!(sem_relay_ha(&desde, false, t0 + seg * 6), seg * 6);
        assert_eq!(sem_relay_ha(&desde, true, t0 + seg * 7), Duration::ZERO);
        // Down again long after the start: counts from now, not from the start of the broadcast.
        assert_eq!(sem_relay_ha(&desde, false, t0 + seg * 60), Duration::ZERO);
        assert_eq!(sem_relay_ha(&desde, false, t0 + seg * 66), seg * 6);
    }

    #[test]
    fn nomes_iguais_ficam_diferentes() {
        let mut n = ["Firefox", "Firefox", "Jogo", "Chat", "Chat"].map(String::from);
        let arquivos = [Some("firefox"), Some("firefox-bin"), Some("jogo"), None, None];
        distinguir(n.iter_mut().zip(arquivos.map(|a| a.map(String::from))).collect());
        assert_eq!(n, ["Firefox (firefox)", "Firefox (firefox-bin)", "Jogo", "Chat", "Chat (2)"]);
    }

    /// Linux ids are `path<TAB>name` or `prop:binary<TAB>name`, Windows ones a path.
    #[test]
    fn programas_pelo_nome_do_executavel() {
        let p = |id: &str, nome: &str| FonteAudio::Programa { id: id.into(), nome: nome.into() };
        let mut a = [
            p("/usr/lib/firefox/firefox\tFirefox", "Firefox"),
            p("/usr/lib/firefox/firefox-bin\tFirefox", "Firefox"),
            p("/opt/discord/Discord\tChromium", "Chromium"),
            p("prop:spotify\tWEBRTC VoiceEngine", "WEBRTC VoiceEngine"),
            p("/usr/lib/chromium/chromium\tChromium", "Chromium"),
            p("/usr/bin/jogo\tJogo", "Jogo"),
            p("prop:jogo\tJogo", "Jogo"),
        ];
        nomes_de_programas(&mut a);
        let nomes: Vec<String> = a.iter().map(|f| match f { FonteAudio::Programa { nome, .. } => nome.clone(), _ => unreachable!() }).collect();
        assert_eq!(
            nomes,
            // The engine's name goes last, the list sorted again by what is read.
            ["Chromium", "Discord (Chromium)", "Firefox (firefox)", "Firefox (firefox-bin)", "Jogo (jogo)", "Jogo (jogo) (2)", "spotify (WEBRTC VoiceEngine)"]
        );
    }
}
