use crate::{escolha::{CODIGO_INVALIDO, LATENCIA, e, nome_curto, parse_codigo}, ritmo::{atraso, tocar, voltar_ao_auto}, transmitir::ponto};
use iroh::protocol::Router;
use iroh_live::{
    ConnectOptions, LinkKind, NetworkSample, Node, Subscription,
    moq_net::{SessionError, auth::Token},
    node::Error as NodeError,
    layout::LiveLayout,
    media::{
        AudioMode, MediaKind, Player, PlayerConfig, RemoteBroadcast, RenditionMode, SlotState, SubscriptionExt, VideoFrames,
        audio::playback::Engine,
    },
    media::Error as MediaError,
};
use std::{future::Future, sync::{Arc, LazyLock, Mutex}, time::{Duration, Instant}};
use tokio::task::JoinSet;

/// How long the relay may introduce the peers before a direct path is required.
pub const ESPERA_DIRETO: Duration = Duration::from_secs(10);
/// How long in a row the stream may run over the relay before it is stopped.
pub const TOLERANCIA_RELAY: Duration = Duration::from_secs(3);
pub const TERMINOU: &str = "A transmissão terminou.";
/// The text for a direct path that never came up; the seconds come from `ESPERA_DIRETO`.
pub fn erro_direto() -> String {
    format!("Não deu para conectar direto em {} s. A internet de um dos lados bloqueia a ligação direta (CGNAT ou 4G).", ESPERA_DIRETO.as_secs())
}
pub const ERRO_RELAY: &str = "A ligação direta caiu. A transmissão foi interrompida para não passar pelo relay.";

/// A source that stopped drawing (a minimized window on Windows) looks the same as a dropped link, so it names both.
pub const CAIU: &str = "A transmissão parou: ela terminou ou a conexão caiu.";
pub const SEM_RESPOSTA: &str = "Sem resposta do transmissor. Confira sua internet e se ele ainda está transmitindo.";
/// A normal end reaches the viewer ~4 s after the last frame (the library waits 3 s for another route);
/// a dropped link only after the idle timeout, ~38 s. Same rule on Android.
const SILENCIO_DE_QUEDA: Duration = Duration::from_secs(10);

/// What to say once the broadcast has closed, given the age of the last frame.
pub fn texto_fim(sem_imagem_ha: Duration) -> &'static str {
    if sem_imagem_ha >= SILENCIO_DE_QUEDA { CAIU } else { TERMINOU }
}

pub struct Sessao {
    player: Arc<Player>,
    remote: RemoteBroadcast,
    sub: Subscription,
    node: Node,
    router: Router,
    engine: Option<Engine>,
    /// Own cursor on the picture, only to learn when it last changed (`sem_imagem_ha`).
    vistos: Mutex<VideoFrames>,
    aberto: Instant,
    /// The pinned quality: its short name and the catalog name the player was given.
    fixada: Mutex<Option<(String, String)>>,
}

/// The goodbyes still on their way, see `Desistencia`.
static SAINDO: LazyLock<Mutex<JoinSet<()>>> = LazyLock::new(Default::default);

/// Closes a connection that was given up on: Cancelar drops the future in the middle of dialing.
struct Desistencia(Option<(Node, Router)>);

impl Drop for Desistencia {
    fn drop(&mut self) {
        if let Some((node, router)) = self.0.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let mut saindo = SAINDO.lock().expect("poisoned");
            while saindo.try_join_next().is_some() {}
            saindo.spawn_on(
                async move {
                    node.shutdown().await;
                    let _ = router.shutdown().await;
                },
                &rt,
            );
        }
    }
}

/// Waits for the connections given up on to say goodbye. Called on the way out of the app, or the sender goes on
/// counting a viewer for ~30 s.
pub async fn esperar_desistencias() {
    let mut saindo = std::mem::take(&mut *SAINDO.lock().expect("poisoned"));
    while saindo.join_next().await.is_some() {}
}

/// A rendition name as it goes to the screen: the other side writes it.
fn para_tela(nome: &str) -> String {
    nome_curto(nome).chars().filter(|c| !c.is_control()).take(16).collect()
}

/// The names worth keeping of a catalog the other side wrote: it could hold thousands, or very long ones.
fn limitar<'a>(nomes: impl Iterator<Item = &'a String>) -> Vec<String> {
    nomes.filter(|n| n.len() <= 64).take(8).cloned().collect()
}

/// Tries again, 2 s apart, until it works or `prazo` is up: an attempt still running then is dropped.
/// The code worked before, so it is never called bad. A session that dies before the announce also reads as a
/// refusal, so only two in a row mean the broadcast is gone (`CAIU`).
async fn insistir<T, F: Future<Output = Result<T, String>>>(mut tentar: impl FnMut() -> F, prazo: Duration) -> Result<T, String> {
    let fim = tokio::time::Instant::now() + prazo;
    let mut ultimo = SEM_RESPOSTA.to_string();
    let mut recusas = 0;
    while recusas < 2 && tokio::time::Instant::now() < fim {
        match tokio::time::timeout_at(fim, tentar()).await {
            Ok(Err(m)) if m == CODIGO_INVALIDO => recusas += 1,
            Ok(Err(m)) => (recusas, ultimo) = (0, m),
            Ok(ok) => return ok,
            Err(_) => break,
        }
        if recusas < 2 {
            tokio::time::sleep_until(fim.min(tokio::time::Instant::now() + Duration::from_secs(2))).await;
        }
    }
    Err(if recusas > 0 { CAIU.to_string() } else { ultimo })
}

fn cancelar(sub: &Subscription) {
    if let Some(s) = sub.session() {
        s.close(SessionError::Cancel.into());
    }
}

/// `conectar` again and again after a dropped link.
pub async fn reconectar(codigo: &str, volume: u8) -> Result<Sessao, String> {
    insistir(|| conectar(codigo, volume), Duration::from_secs(60)).await
}

pub async fn conectar(codigo: &str, volume: u8) -> Result<Sessao, String> {
    let t = parse_codigo(codigo)?;
    // The broadcaster admits only peers that present the last path segment (the random name) as token.
    let senha: Token = t.path().as_str().rsplit('/').next().unwrap_or_default().parse().map_err(|_| CODIGO_INVALIDO.to_string())?;
    let ep = ponto().bind().await.map_err(e)?;
    let node = Node::new(ep.clone(), LiveLayout::default().config());
    let router = Router::builder(ep).spawn();
    let mut desistencia = Desistencia(Some((node.clone(), router.clone())));
    // On an error the guard closes the endpoint, even if the caller gives up at that very moment.
    match abrir(&node, &t, senha).await {
        Ok((sub, remote, player, engine)) => {
            desistencia.0 = None;
            // Before the first sound, not when the window next repaints.
            player.set_volume(ganho(volume));
            let vistos = Mutex::new(player.video_frames());
            Ok(Sessao { player, remote, sub, node, router, engine, vistos, aberto: Instant::now(), fixada: Mutex::new(None) })
        }
        Err(m) => Err(m),
    }
}

/// Squared, because loudness is not linear: half the bar should sound like half. Same curve on Android.
fn ganho(pct: u8) -> f32 {
    (f32::from(pct.min(100)) / 100.0).powi(2)
}

fn erro_catalogo(err: MediaError) -> String {
    match err {
        MediaError::Closed { .. } => TERMINOU.to_string(),
        // `catalog_within` reports its 15 s timeout as `Catalog`; same words as the Android app.
        MediaError::Catalog { .. } => {
            "Sem resposta do transmissor em 15 s. Ele ainda está transmitindo? Os dois precisam da mesma versão do MKV Live.".to_string()
        }
        other => e(other),
    }
}

/// Polls `relay` every 100 ms until it reads `Some(false)` (direct). `None` is no reading yet and keeps waiting.
/// If `fechou` resolves first the broadcaster left, which is not a blocked network.
async fn esperar_direto(
    mut relay: impl FnMut() -> Option<bool>,
    limite: Duration,
    fechou: impl Future<Output = ()>,
) -> Result<(), String> {
    let espera = async {
        let fim = tokio::time::Instant::now() + limite;
        loop {
            if relay() == Some(false) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= fim {
                return Err(erro_direto());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        r = espera => r,
        () = fechou => Err(TERMINOU.to_string()),
    }
}

/// `(relayed, rtt)` of a link. Relayed when it is a relay link or the sample says so, even with no RTT yet
/// (then `Duration::ZERO`). A direct sample without RTT is an empty sample, which counts as no reading.
fn leitura(kind: LinkKind, amostra: &NetworkSample) -> Option<(bool, Duration)> {
    if kind == LinkKind::Relay || amostra.relayed {
        Some((true, amostra.rtt.unwrap_or_default()))
    } else {
        Some((false, amostra.rtt?))
    }
}

fn ligacao(sub: &Subscription) -> Option<(bool, Duration)> {
    let l = sub.serving_link()?;
    leitura(l.kind, &l.sample)
}

/// A truncated code still parses (the path is free-form) but carries the wrong token. The peer then
/// refuses the session, or ends it before announcing the path: both mean the code is not the live one.
/// When that end arrives before the subscribe asks, the session has no grant left, and the library says the grant "may
/// publish []". A path the library cannot resolve or reach is one more code that does not lead to a broadcast.
fn erro_conexao(err: NodeError) -> String {
    match err {
        NodeError::Refused { .. } | NodeError::NotAnnounced { .. } | NodeError::Unresolved { .. } | NodeError::NoRoute { .. } => {
            CODIGO_INVALIDO.to_string()
        }
        NodeError::NotGranted { publish_prefixes, .. } if publish_prefixes.is_empty() => CODIGO_INVALIDO.to_string(),
        // Nobody answered the dial: the broadcaster is off, or one side has no internet.
        NodeError::Transport { .. } => SEM_RESPOSTA.to_string(),
        other => e(other),
    }
}

type Aberto = (Subscription, RemoteBroadcast, Arc<Player>, Option<Engine>);

async fn abrir(node: &Node, t: &iroh_live::BroadcastTicket, senha: Token) -> Result<Aberto, String> {
    let sub = tokio::time::timeout(Duration::from_secs(20), async {
        // The session must open with the token; `subscribe_ticket` then reuses it.
        node.connect_with(t.peer(), ConnectOptions::default().with_token(senha)).await.map_err(erro_conexao)?;
        node.subscribe_ticket(t).await.map_err(erro_conexao)
    })
    .await
    .map_err(|_| "Sem resposta do transmissor em 20 s. Ele ainda está transmitindo?".to_string())??;
    let remote = sub.remote_broadcast();
    if let Err(err) = remote.catalog_within(Duration::from_secs(15)).await {
        cancelar(&sub);
        return Err(erro_catalogo(err));
    }
    if let Err(m) = esperar_direto(|| ligacao(&sub).map(|(relay, _)| relay), ESPERA_DIRETO, remote.closed()).await {
        cancelar(&sub);
        return Err(m);
    }
    // Open waits on a driver thread; without a deadline a broken sound stack would hold the picture back.
    let engine = tokio::time::timeout(Duration::from_secs(5), Engine::open(Default::default())).await.ok().and_then(Result::ok);
    let config = PlayerConfig::default()
        .with_latency(LATENCIA)
        .with_audio(AudioMode::play_or_decode(engine.clone()));
    let player = match tocar(&sub, &remote, config) {
        Ok(p) => p,
        Err(err) => {
            cancelar(&sub);
            return Err(e(err));
        }
    };
    Ok((sub, remote, player, engine))
}

impl Sessao {
    pub fn frames(&self) -> VideoFrames {
        self.player.video_frames()
    }

    /// Catalog names of the newest catalog, best first. The publisher adds them as its encoders start.
    fn nomes(&self) -> Vec<String> {
        let catalogo = self.remote.catalog();
        let catalogo = catalogo.borrow();
        catalogo.as_ref().map(|c| limitar(c.video.ranked().map(|(n, _)| n))).unwrap_or_default()
    }

    /// Short names ("1080p"), best first, no repeats.
    pub fn rendicoes(&self) -> Vec<String> {
        let mut curtos = Vec::new();
        for nome in self.nomes() {
            let curto = para_tela(&nome);
            if !curtos.contains(&curto) {
                curtos.push(curto);
            }
        }
        // By height, not by the catalog's order: while the rungs are rebuilt one by one their sizes cross.
        curtos.sort_by_key(|n| std::cmp::Reverse(n.trim_end_matches('p').parse::<u32>().unwrap_or(0)));
        curtos
    }

    /// `None` = Auto; `Some(nome)` pins that rendition (the player falls back if it cannot play it).
    pub fn escolher_rendicao(&self, nome: Option<String>) {
        let fixada = nome.map(|curto| {
            let cheio = self.nomes().into_iter().find(|n| para_tela(n) == curto).unwrap_or_else(|| curto.clone());
            (curto, cheio)
        });
        match &fixada {
            Some((_, cheio)) => self.player.set_rendition(RenditionMode::pinned(cheio.clone())),
            None => voltar_ao_auto(&self.player),
        }
        *self.fixada.lock().expect("poisoned") = fixada;
    }

    /// Keeps a pinned quality pinned when the publisher renames it. Call on every repaint.
    pub fn acompanhar(&self) {
        let mut fixada = self.fixada.lock().expect("poisoned");
        let Some((curto, cheio)) = fixada.as_mut() else { return };
        if let Some(novo) = renomeada(curto, cheio, &self.nomes()) {
            self.player.set_rendition(RenditionMode::pinned(novo.clone()));
            *cheio = novo;
        }
    }

    /// 0 to 100 %. The mixer ramps the change, so dragging does not click.
    pub fn volume(&self, pct: u8) {
        self.player.set_volume(ganho(pct));
    }

    /// Rendition actually on screen.
    pub fn rendicao_atual(&self) -> Option<String> {
        self.player.status().borrow().rendition.as_deref().map(para_tela)
    }

    pub fn terminou(&self) -> bool {
        // Player Failed is not terminal: the selector backs off to another rendition.
        self.remote.is_closed() || matches!(self.player.status().borrow().video, SlotState::Ended)
    }

    /// `(relayed, rtt)`, or `None` while the serving link has no reading. `Duration::ZERO` is an unmeasured RTT.
    pub fn conexao(&self) -> Option<(bool, Duration)> {
        ligacao(&self.sub)
    }

    /// Why the picture plays silently, or `None` with sound.
    /// Audio may join the catalog after the video, so ask every frame.
    pub fn som(&self) -> Option<&'static str> {
        if self.remote.catalog().borrow().as_ref().is_some_and(|c| c.audio.renditions.is_empty()) {
            // Never published, or it died.
            Some("sem áudio")
        } else if self.engine.is_none() {
            Some("sem saída de som neste PC: ligue um fone ou caixa e assista de novo")
        } else if matches!(self.player.status().borrow().audio, SlotState::Failed(_)) {
            Some("o som falhou")
        } else {
            None
        }
    }

    /// One line about the stream, for the tooltip.
    pub fn detalhes(&self) -> String {
        let video = self.player.stats().video;
        let quadros = self.player.timeline();
        // The link's own sample: the player's has the loss `ritmo` makes up to step the quality down.
        let link = self.sub.serving_link().map(|l| l.sample).unwrap_or_default();
        linha(
            video.as_ref().and_then(|v| v.size).map(|s| (s.width, s.height)),
            video.as_ref().and_then(|v| v.fps),
            self.player.status().borrow().decoder.as_deref(),
            link.loss,
            quadros.iter().any(|q| q.kind == MediaKind::Video).then(|| atraso(&quadros, Instant::now()).unwrap_or_default()),
            link.throughput,
        )
    }

    /// Time since the last new video frame, or since the session opened while none has arrived.
    pub fn sem_imagem_ha(&self) -> Duration {
        let mut f = self.vistos.lock().expect("poisoned");
        drop(f.try_next());
        f.sent_at().unwrap_or(self.aberto).elapsed()
    }

    pub async fn fechar(self) {
        cancelar(&self.sub);
        self.node.shutdown().await;
        let _ = self.router.shutdown().await;
    }
}

/// The catalog name to pin now, when the one the player was given (`cheio`) is gone and `curto` is back under another.
fn renomeada(curto: &str, cheio: &str, nomes: &[String]) -> Option<String> {
    if nomes.iter().any(|n| n == cheio) {
        return None;
    }
    nomes.iter().find(|n| para_tela(n) == curto).cloned()
}

/// "1920x1080, 60 fps, vaapi, perda 0,2 %, atraso 45 ms, 7,8 Mbps", without what was not measured.
fn linha(tamanho: Option<(u32, u32)>, fps: Option<u32>, decoder: Option<&str>, perda: Option<f64>, atraso: Option<Duration>, bits: Option<u64>) -> String {
    let virgula = |x: f64| format!("{x:.1}").replace('.', ",");
    [
        tamanho.map(|(l, a)| format!("{l}x{a}")),
        fps.map(|f| format!("{f} fps")),
        decoder.map(str::to_string),
        perda.map(|p| format!("perda {} %", virgula(p * 100.0))),
        atraso.map(|a| format!("atraso {} ms", a.as_millis())),
        bits.map(|b| format!("{} Mbps", virgula(b as f64 / 1e6))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::Watcher;
    use iroh_live::media::video::decode::Backend;
    use crate::{escolha::{FonteAudio, Qualidade}, transmitir::publicar};
    use iroh_live::media::{AudioSource, VideoFormat, VideoSource, audio, video::{self, FrameRate, Size}};

    #[test]
    fn volume_vira_ganho() {
        assert_eq!((ganho(0), ganho(50), ganho(100), ganho(200)), (0.0, 0.25, 1.0, 1.0));
    }

    #[test]
    fn erro_catalogo_mapeia_timeout() {
        // The library builds the 15 s timeout with `Error::catalog_msg`. `Closed` is not tested: building it needs the n0_error macros, which this crate does not depend on.
        let timeout = MediaError::catalog_msg("the broadcast sent no catalog within 15s, or sent one this build could not read");
        assert_eq!(erro_catalogo(timeout), "Sem resposta do transmissor em 15 s. Ele ainda está transmitindo? Os dois precisam da mesma versão do MKV Live.");
    }

    #[tokio::test(start_paused = true)]
    async fn esperar_direto_desiste_em_10s() {
        let r = esperar_direto(|| Some(true), ESPERA_DIRETO, std::future::pending()).await;
        assert_eq!(r, Err(erro_direto()));
        assert!(erro_direto().contains("em 10 s"));
        assert_eq!(esperar_direto(|| Some(false), ESPERA_DIRETO, std::future::pending()).await, Ok(()));
        // Starts relayed, turns direct after 4 s of hole punching.
        let mut n = 0;
        let r = esperar_direto(
            || {
                n += 1;
                Some(n <= 40)
            },
            ESPERA_DIRETO,
            std::future::pending(),
        )
        .await;
        assert_eq!(r, Ok(()));
        // No reading yet keeps waiting until the limit.
        assert_eq!(esperar_direto(|| None, ESPERA_DIRETO, std::future::pending()).await, Err(erro_direto()));
        // The broadcaster leaves inside the wait: "terminou", not the CGNAT text.
        let fechou = tokio::time::sleep(Duration::from_secs(2));
        assert_eq!(esperar_direto(|| Some(true), ESPERA_DIRETO, fechou).await, Err("A transmissão terminou.".to_string()));
    }

    #[test]
    fn leitura_decide_relay_sem_rtt() {
        let ms20 = Duration::from_millis(20);
        let rtt = Some(ms20);
        let amostra = |relayed, rtt| NetworkSample { relayed, rtt, ..Default::default() };
        // Relayed with no rtt: still relayed, ping left out (ZERO).
        assert_eq!(leitura(LinkKind::Direct, &amostra(true, None)), Some((true, Duration::ZERO)));
        assert_eq!(leitura(LinkKind::Relay, &amostra(false, None)), Some((true, Duration::ZERO)));
        assert_eq!(leitura(LinkKind::Relay, &amostra(false, rtt)), Some((true, ms20)));
        assert_eq!(leitura(LinkKind::Direct, &amostra(false, rtt)), Some((false, ms20)));
        // Empty sample of a direct link: no reading yet.
        assert_eq!(leitura(LinkKind::Direct, &amostra(false, None)), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_publica_e_assiste() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let a = AudioSource::tone(440.0, audio::Layout::Stereo).unwrap();
        let t = publicar(v, Some(a), Qualidade::Media, false).await.unwrap();
        // A pasted code often carries spaces and line breaks around it.
        let sessao = conectar(&format!("  {}\n", t.codigo), 100).await.unwrap();
        // The publisher adds renditions as its encoders start, so the list fills in after connecting.
        let mut r = sessao.rendicoes();
        for _ in 0..50 {
            if r.contains(&"720p".to_string()) && r.contains(&"480p".to_string()) { break; }
            tokio::time::sleep(Duration::from_millis(200)).await;
            r = sessao.rendicoes();
        }
        assert!(r.contains(&"720p".to_string()) && r.contains(&"480p".to_string()), "{r:?}");
        assert!(!sessao.terminou());
        assert_eq!(sessao.conexao().map(|(relay, _)| relay), Some(false));
        sessao.escolher_rendicao(Some("480p".into()));
        let mut ok = false;
        for _ in 0..50 {
            if sessao.rendicao_atual().as_deref() == Some("480p") { ok = true; break; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ok, "rendicao_atual() não virou 480p em 10 s: {:?}", sessao.rendicao_atual());
        assert!(sessao.sem_imagem_ha() < Duration::from_secs(3), "{:?}", sessao.sem_imagem_ha());
        // Back to Auto: the next reading of the link says nothing learned before the pin holds.
        let antes = crate::ritmo::PERCURSO.load(std::sync::atomic::Ordering::Relaxed);
        sessao.escolher_rendicao(None);
        assert!(crate::ritmo::PERCURSO.load(std::sync::atomic::Ordering::Relaxed) > antes);
        sessao.escolher_rendicao(Some("480p".into()));
        // The tooltip line reads the live player; frames per second need one second of pictures.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let d = sessao.detalhes();
        eprintln!("detalhes: {d}");
        assert!(d.starts_with("854x480, ") && d.contains(" fps, ") && d.contains("atraso "), "{d}");
        t.parar().await;
        let mut ok = false;
        for _ in 0..50 {
            if sessao.terminou() { ok = true; break; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ok, "terminou() não virou true em 10 s");
        // With the broadcast gone no frame arrives, so the freeze time must reach the 3 s the strip shows.
        let mut congelou = false;
        for _ in 0..75 {
            if sessao.sem_imagem_ha() >= Duration::from_secs(3) { congelou = true; break; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(congelou, "sem_imagem_ha() não chegou a 3 s em 15 s: {:?}", sessao.sem_imagem_ha());
        sessao.fechar().await;
    }

    /// The fallback when the hardware decoder gives nothing: software must read what this PC's encoder sends
    /// (VAAPI here) and hand out I420.
    #[tokio::test(flavor = "multi_thread")]
    async fn decodificador_de_software_le_o_que_este_pc_envia() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        let p = sessao.remote.play(PlayerConfig::default().with_decoder(Backend::Software)).unwrap();
        let mut quadros = p.video_frames();
        let q = tokio::time::timeout(Duration::from_secs(10), quadros.next()).await.expect("nenhum quadro em 10 s").unwrap();
        assert!(matches!(q.surface, video::Surface::I420(_)), "quadro não veio em I420");
        drop(p);
        t.parar().await;
        sessao.fechar().await;
    }

    /// Nobody answers at this id: the transport gives up on its own, after ~10 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn transmissor_desligado_nao_fala_em_transporte() {
        let id = iroh::SecretKey::generate().public();
        let codigo = LiveLayout::default().ticket(id, "mkv-live").unwrap().to_string();
        let r = conectar(&codigo, 100).await.map(|_| ());
        assert_eq!(r, Err(SEM_RESPOSTA.to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sem_audio_segue_o_catalogo() {
        let video = || VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        // No audio published.
        let t = publicar(video(), None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        assert_eq!(sessao.som(), Some("sem áudio"));
        t.parar().await;
        sessao.fechar().await;
        // Audio that dies in the middle leaves the catalog.
        let (tx, a) = AudioSource::push(iroh_live::media::AudioFormat { sample_rate: 48_000, layout: audio::Layout::Stereo });
        let t = publicar(video(), Some(a), Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        let esperado = |sem: bool| {
            let s = &sessao;
            async move {
                for _ in 0..50 {
                    if s.som().is_some() == sem { return true; }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                false
            }
        };
        assert!(esperado(false).await, "o áudio não entrou no catálogo");
        drop(tx);
        assert!(esperado(true).await, "o áudio morto continua no catálogo: {:?}", sessao.player.status().borrow().audio);
        t.parar().await;
        sessao.fechar().await;
    }

    /// The strip tells a normal end from a dropped link by the picture's age, so a normal end must be quick.
    #[tokio::test(flavor = "multi_thread")]
    async fn fim_normal_nao_parece_queda() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let parou = Instant::now();
        let parar = tokio::spawn(t.parar());
        while !sessao.terminou() {
            assert!(parou.elapsed() < Duration::from_secs(20), "não terminou");
            sessao.sem_imagem_ha();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ha = sessao.sem_imagem_ha();
        assert_eq!(texto_fim(ha), TERMINOU);
        parar.await.unwrap();
        sessao.fechar().await;
    }

    #[test]
    fn fim_por_queda_e_outro_texto() {
        // Measured: ~3.8 s for a normal end, ~38 s for a silent peer.
        assert_eq!(texto_fim(Duration::from_millis(3800)), TERMINOU);
        assert_eq!(texto_fim(Duration::from_millis(9900)), TERMINOU);
        assert_eq!(texto_fim(Duration::from_secs(10)), CAIU);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codigo_sem_senha_e_recusado() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let certo = parse_codigo(&t.codigo).unwrap();
        let errado = LiveLayout::default().ticket(certo.peer(), "mkv-live").unwrap().to_string();
        let r = tokio::time::timeout(Duration::from_secs(40), conectar(&errado, 100)).await;
        // The exact copy shows it was refused, not an unrelated timeout or an English error.
        assert_eq!(r.map(|r| r.map(|_| ())), Ok(Err(crate::escolha::CODIGO_INVALIDO.to_string())));
        t.parar().await;
    }

    /// When the refusal (or a drop) ends the session before the subscribe asks, the library blames its own grant, in
    /// English and with the code's secret in it. Closing the session first makes that order certain.
    #[tokio::test(flavor = "multi_thread")]
    async fn sessao_que_acaba_antes_de_assinar_nao_fala_em_grant() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let certo = parse_codigo(&t.codigo).unwrap();
        let ep = ponto().bind().await.unwrap();
        let node = Node::new(ep, LiveLayout::default().config());
        let senha: Token = certo.path().as_str().rsplit('/').next().unwrap().parse().unwrap();
        let sessao = node.connect_with(certo.peer(), ConnectOptions::default().with_token(senha)).await.unwrap();
        sessao.close(SessionError::Cancel.into());
        tokio::time::timeout(Duration::from_secs(10), async {
            while sessao.grant().allows_publish(certo.path().as_str()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a sessão não saiu");
        let erro = sessao.subscribe(certo.path().clone()).await.map(|_| ()).unwrap_err();
        let cru = erro.to_string();
        assert!(cru.contains("does not let it publish") && cru.ends_with("it may publish []"), "{cru}");
        assert_eq!(erro_conexao(erro), CODIGO_INVALIDO);
        node.shutdown().await;
        t.parar().await;
    }

    /// The library's own words for these name the path, secret included.
    #[tokio::test(flavor = "multi_thread")]
    async fn caminho_sem_rota_ou_sem_resolver_fala_portugues() {
        let ep = ponto().bind().await.unwrap();
        let node = Node::new(ep, LiveLayout::default().config());
        // This node as the publisher of a path it does not publish: the library has no way to reach it.
        let codigo = LiveLayout::default().ticket(node.id(), "mkv-live-0123456789abcdef0123456789abcdef").unwrap();
        let sem_rota = node.subscribe_ticket(&codigo).await.map(|_| ()).unwrap_err();
        assert!(matches!(sem_rota, NodeError::NoRoute { .. }), "{sem_rota:?}");
        let path = codigo.path().clone();
        let sem_resolver = n0_error::e!(NodeError::Unresolved { path, source: iroh_live::moq_net::Error::Timeout });
        for erro in [sem_rota, sem_resolver] {
            assert_eq!(erro_conexao(erro), CODIGO_INVALIDO);
        }
        node.shutdown().await;
    }

    /// mDNS tells the whole network this PC's id, and a DNS lookup sends the broadcaster's id in clear text.
    #[tokio::test(flavor = "multi_thread")]
    async fn o_app_so_busca_por_pkarr() {
        let buscas = |ep: &iroh::Endpoint| format!("{:?}", ep.address_lookup().unwrap());
        // Control: the library's default does look up in DNS, and it shows in this text.
        let padrao = iroh_live::EndpointConfig::default().bind().await.unwrap();
        assert!(buscas(&padrao).contains("DnsAddressLookup"), "{}", buscas(&padrao));
        padrao.close().await;
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        for ep in [t.node.endpoint(), sessao.node.endpoint()] {
            let b = buscas(ep);
            assert!(!b.contains("Mdns") && !b.contains("DnsAddressLookup"), "{b}");
            assert!(b.contains("PkarrPublisher") && b.contains("PkarrResolver"), "{b}");
        }
        sessao.fechar().await;
        t.parar().await;
    }

    /// The code is to watch: its holder must not push anything into the broadcaster's node.
    #[tokio::test(flavor = "multi_thread")]
    async fn quem_tem_o_codigo_assiste_mas_nao_publica() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        assert!(chega_em(&mut sessao.frames(), Size::new(1280, 720)).await, "não assistiu");
        let layout = LiveLayout::default();
        let _intruso: iroh_live::media::LocalBroadcast = layout.publish(&sessao.node, "intruso").unwrap();
        let caminho = layout.path(sessao.node.id(), "intruso").unwrap();
        // The broadcaster reads the viewer's side of the link it accepted.
        let aceita = t.node.sessions().get().first().cloned().expect("sem sessão");
        let r = tokio::time::timeout(Duration::from_secs(5), aceita.subscribe(caminho)).await;
        assert!(!matches!(r, Ok(Ok(_))), "o transmissor recebeu o que o visor publicou");
        sessao.fechar().await;
        t.parar().await;
    }

    /// The wrong ticket above also names a path that does not exist. This one has the right path and no token.
    #[tokio::test(flavor = "multi_thread")]
    async fn visor_sem_token_nao_ve_a_transmissao() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        let certo = parse_codigo(&t.codigo).unwrap();
        let ep = ponto().bind().await.unwrap();
        let node = Node::new(ep, LiveLayout::default().config());
        let r = tokio::time::timeout(Duration::from_secs(15), node.subscribe_ticket(&certo)).await;
        assert!(!matches!(r, Ok(Ok(_))), "visor sem token recebeu a transmissão");
        node.shutdown().await;
        t.parar().await;
    }

    #[tokio::test(start_paused = true)]
    async fn insistir_ate_60_s() {
        let prazo = Duration::from_secs(60);
        let fora = || "fora".to_string();
        let (mut n, t0) = (0, tokio::time::Instant::now());
        // Comes back on the fourth try, 2 s apart.
        let r = insistir(|| { n += 1; std::future::ready(if n < 4 { Err(fora()) } else { Ok(n) }) }, prazo).await;
        assert_eq!((r, t0.elapsed()), (Ok(4), Duration::from_secs(6)));
        // Never comes back: gives up at 60 s, with the last reason.
        let t0 = tokio::time::Instant::now();
        let r: Result<(), _> = insistir(|| std::future::ready(Err(fora())), prazo).await;
        assert_eq!((r, t0.elapsed()), (Err(fora()), prazo));
        // An attempt still running at the deadline is dropped there, and the last error stands.
        let (mut n, t0) = (0, tokio::time::Instant::now());
        let r: Result<(), _> = insistir(
            || {
                n += 1;
                let primeira = n == 1;
                async move {
                    if !primeira {
                        std::future::pending::<()>().await;
                    }
                    Err("fora".to_string())
                }
            },
            prazo,
        )
        .await;
        assert_eq!((r, t0.elapsed()), (Err(fora()), prazo));
        // The code worked before. One refusal can be a session that died before the announce; two in a row mean
        // the broadcast is gone, and the answer is never the bad code text.
        let roteiro = |passos: &'static [Option<&'static str>]| {
            let mut n = 0;
            move || {
                let passo = passos.get(n).copied().flatten();
                n += 1;
                async move {
                    match passo {
                        Some("ok") => Ok(()),
                        Some(m) => Err(m.to_string()),
                        None => std::future::pending().await,
                    }
                }
            }
        };
        const RECUSA: Option<&str> = Some(CODIGO_INVALIDO);
        let t0 = tokio::time::Instant::now();
        let r = insistir(roteiro(&[RECUSA, RECUSA]), prazo).await;
        assert_eq!((r, t0.elapsed()), (Err(CAIU.to_string()), Duration::from_secs(2)));
        // Any other error in between starts the count again.
        assert_eq!(insistir(roteiro(&[RECUSA, Some("fora"), RECUSA, Some("ok")]), prazo).await, Ok(()));
        // Time runs out after a single refusal.
        let t0 = tokio::time::Instant::now();
        let r = insistir(roteiro(&[RECUSA, None]), prazo).await;
        assert_eq!((r, t0.elapsed()), (Err(CAIU.to_string()), prazo));
    }

    #[test]
    fn fixacao_segue_o_novo_nome() {
        let nomes = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(renomeada("1080p", "1080p", &nomes(&["1080p", "720p"])), None);
        assert_eq!(renomeada("1080p", "1080p", &nomes(&["1080p/1", "720p"])), Some("1080p/1".into()));
        assert_eq!(renomeada("1080p", "1080p/1", &nomes(&["1080p"])), Some("1080p".into()));
        // Gone for now (the ladder is being rebuilt): the pin waits for it.
        assert_eq!(renomeada("1080p", "1080p", &nomes(&["720p"])), None);
    }

    /// The names come from the other side: nothing there says how many or how long.
    #[test]
    fn nomes_de_qualidade_tem_limite() {
        let mut nomes = vec!["x".repeat(65), "y".repeat(64)];
        nomes.extend((0..100).map(|i| format!("{i}p")));
        let n = limitar(nomes.iter());
        assert_eq!((n.len(), &n[0], n[1].as_str()), (8, &nomes[1], "0p"));
        assert_eq!(para_tela("10\u{1b}80p\n/1"), "1080p");
        assert_eq!(para_tela(&"ç".repeat(40)), "ç".repeat(16));
        // A pin made by what is on screen still finds the catalog's own name.
        assert_eq!(renomeada("1080p", "1080p", &["10\u{7}80p/1".to_string()]), Some("10\u{7}80p/1".to_string()));
    }

    #[test]
    fn detalhes_omitem_o_que_nao_foi_medido() {
        let tudo = linha(Some((1920, 1080)), Some(60), Some("vaapi"), Some(0.002), Some(Duration::from_millis(45)), Some(7_800_000));
        assert_eq!(tudo, "1920x1080, 60 fps, vaapi, perda 0,2 %, atraso 45 ms, 7,8 Mbps");
        assert_eq!(linha(None, Some(60), None, None, None, None), "60 fps");
        assert_eq!(linha(None, None, None, None, None, None), "");
    }

    /// Closing the app while connecting: the goodbye has to leave before the process does.
    #[tokio::test(flavor = "multi_thread")]
    async fn fechar_o_app_espera_quem_desistiu() {
        let ep = ponto().bind().await.unwrap();
        let node = Node::new(ep.clone(), LiveLayout::default().config());
        let router = Router::builder(ep.clone()).spawn();
        drop(Desistencia(Some((node, router))));
        tokio::time::timeout(Duration::from_secs(10), esperar_desistencias()).await.expect("não terminou");
        assert!(ep.is_closed(), "o endpoint ficou aberto");
    }

    /// 60 fps with each capture time up to 0.4 ms off, as a real capture delivers them.
    fn fonte_que_treme() -> VideoSource {
        let size = Size::new(854, 480);
        let formato = VideoFormat { size, rate: FrameRate::new(60, 1).unwrap() };
        VideoSource::spawn("treme", formato, move |quadros| {
            let t0 = Instant::now();
            for n in 0.. {
                let passo = Duration::from_micros(n * 16_667);
                std::thread::sleep(passo.saturating_sub(t0.elapsed()));
                let ts = iroh_live::moq_net::Timestamp::from_micros(passo.as_micros() as u64 + 600 + n * 7919 % 801).unwrap();
                // Already I420: a debug build takes longer than a frame to convert 60 pictures a second.
                let cinza = video::Surface::I420(video::I420::new(size, vec![128; 854 * 480 * 3 / 2]).unwrap());
                if quadros.push(video::Frame::new(ts, cinza)).is_err() {
                    break;
                }
            }
            Ok(())
        })
        .unwrap()
    }

    /// The 30 fps the smallest rung comes to must be one picture in two, not 20 to 30 fps at random.
    #[tokio::test(flavor = "multi_thread")]
    async fn o_480p_sai_regular_de_uma_fonte_a_60() {
        let t = publicar(fonte_que_treme(), None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        let mut tela = sessao.frames();
        sessao.escolher_rendicao(Some("480p".into()));
        for _ in 0..50 {
            if sessao.rendicao_atual().as_deref() == Some("480p") { break; }
            sessao.escolher_rendicao(Some("480p".into()));
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(sessao.rendicao_atual().as_deref(), Some("480p"));
        assert!(chega_em(&mut tela, Size::new(854, 480)).await);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let desde = Instant::now();
        tokio::time::sleep(Duration::from_secs(6)).await;
        let quadros: Vec<_> = sessao.player.timeline().into_iter().filter(|q| q.kind == MediaKind::Video && q.decoded >= desde).collect();
        assert!(quadros.len() > 100, "{} quadros em 6 s", quadros.len());
        let buracos: Vec<_> = quadros.windows(2).map(|q| q[1].pts.saturating_sub(q[0].pts)).filter(|d| *d > Duration::from_millis(40)).collect();
        assert!(buracos.is_empty(), "{} de {} intervalos acima de 40 ms: {:?}", buracos.len(), quadros.len(), &buracos[..buracos.len().min(5)]);
        t.parar().await;
        sessao.fechar().await;
    }

    /// Cancelar drops the connecting future: the endpoint behind it has to close.
    #[tokio::test(flavor = "multi_thread")]
    async fn desistir_de_conectar_fecha_o_endpoint() {
        let ep = ponto().bind().await.unwrap();
        let node = Node::new(ep.clone(), LiveLayout::default().config());
        let router = Router::builder(ep.clone()).spawn();
        drop(Desistencia(Some((node, router))));
        tokio::time::timeout(Duration::from_secs(5), ep.closed()).await.expect("o endpoint ficou aberto");
    }

    /// A 60 fps source of flat grey whose size is `TAMANHOS[passo]`.
    fn fonte_que_muda(passo: Arc<std::sync::atomic::AtomicUsize>) -> VideoSource {
        let formato = VideoFormat { size: Size::new(1280, 720), rate: FrameRate::new(60, 1).unwrap() };
        VideoSource::spawn("muda", formato, move |quadros| {
            let t0 = std::time::Instant::now();
            loop {
                let (l, a) = TAMANHOS[passo.load(std::sync::atomic::Ordering::Relaxed)];
                let size = Size::new(l, a);
                let cinza = vec![128; (l * a * 4) as usize];
                let ts = iroh_live::moq_net::Timestamp::from_micros(t0.elapsed().as_micros() as u64).unwrap();
                let quadro = video::Frame::new(ts, video::Surface::rgba(&cinza, size).unwrap());
                if quadros.push(quadro).is_err() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(16));
            }
        })
        .unwrap()
    }

    /// Shrinks twice, then grows back.
    const TAMANHOS: [(u32, u32); 4] = [(1280, 720), (800, 600), (320, 240), (1280, 720)];

    async fn chega_em(quadros: &mut VideoFrames, size: Size) -> bool {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(q) = quadros.next().await {
                if q.size() == size {
                    // Grey in, grey out: a copy that failed on the way gives black.
                    if let video::Surface::I420(i) = &q.surface {
                        assert!(i.y()[0].abs_diff(126) < 8, "o cinza chegou como {}", i.y()[0]);
                    }
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    /// The broadcaster resizes the window: the picture keeps its shape, and a pinned viewer stays pinned.
    #[tokio::test(flavor = "multi_thread")]
    async fn janela_redimensionada_chega_sem_esticar() {
        let passo = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = publicar(fonte_que_muda(passo.clone()), None, Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();
        sessao.escolher_rendicao(Some("720p".into()));
        let software = sessao.remote.play(PlayerConfig::default().with_decoder(Backend::Software)).unwrap();
        // Pinned too: left in Auto it takes a few seconds to climb back while the rungs are rebuilt one by one.
        software.set_rendition(RenditionMode::pinned("720p"));
        let (mut na_tela, mut soft) = (sessao.frames(), software.video_frames());
        assert!(chega_em(&mut na_tela, Size::new(1280, 720)).await, "sem imagem inicial");
        for (i, (l, a)) in TAMANHOS.into_iter().enumerate().skip(1) {
            passo.store(i, std::sync::atomic::Ordering::Relaxed);
            let t0 = Instant::now();
            let chegou = async {
                // The UI calls `acompanhar` on every repaint.
                loop {
                    sessao.acompanhar();
                    let r = sessao.rendicoes();
                    assert!(r.iter().all(|n| !n.contains('/')), "{r:?}");
                    let tela = sessao.player.video_frames().current().map(|q| q.size());
                    if tela == Some(Size::new(l, a)) && sessao.rendicao_atual().as_deref() == Some("720p") {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let r = tokio::time::timeout(Duration::from_secs(15), chegou).await;
            assert!(r.is_ok(), "não chegou {l}x{a} em 720p: {:?} {:?}", sessao.nomes(), sessao.player.status().borrow());
            eprintln!("{l}x{a} em {:?}: {:?} {:?}", t0.elapsed(), sessao.nomes(), sessao.player.status().borrow().mode);
            assert!(matches!(&sessao.player.status().borrow().mode, RenditionMode::Pinned(n) if n.starts_with("720p")), "perdeu a fixação");
            assert!(chega_em(&mut soft, Size::new(l, a)).await, "software não recebeu {l}x{a}");
        }
        drop(software);
        t.parar().await;
        sessao.fechar().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conta_quem_esta_assistindo() {
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, None, Qualidade::Media, false).await.unwrap();
        assert_eq!(t.assistindo(), 0);
        let um = conectar(&t.codigo, 100).await.unwrap();
        let dois = conectar(&t.codigo, 100).await.unwrap();
        assert_eq!(t.assistindo(), 2);
        um.fechar().await;
        dois.fechar().await;
        let mut ok = false;
        for _ in 0..50 {
            if t.assistindo() == 0 { ok = true; break; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ok, "ainda conta {} depois de saírem", t.assistindo());
        t.parar().await;
    }

    fn rms(v: &[f32]) -> f32 {
        if v.is_empty() { return 0.0; }
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    /// RMS of what the viewer decoded in `[from, to)` after `t0`.
    fn rms_janela(frames: &[(Duration, f32, usize)], from: Duration, to: Duration) -> f32 {
        let (soma, n) = frames
            .iter()
            .filter(|(t, ..)| *t >= from && *t < to)
            .fold((0.0f32, 0usize), |(s, n), (_, r, len)| (s + r * r * *len as f32, n + len));
        if n == 0 { 0.0 } else { (soma / n as f32).sqrt() }
    }

    /// Linux: "Sistema todo" must not record the viewer's own playback. A tone burst seeds
    /// the loop; with the old sink-monitor capture the tail stayed far above the floor.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de PipeWire e alto-falante"]
    async fn sistema_todo_nao_recaptura_o_proprio_som() {
        medir_sistema_todo(false).await;
    }

    /// Same, with the playing viewer in a second process of this same binary: the real
    /// "two windows on one PC" case, where the viewer's pid is not ours.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de PipeWire e alto-falante"]
    async fn sistema_todo_nao_recaptura_o_som_de_outro_processo() {
        medir_sistema_todo(true).await;
    }

    /// Child process of the test above: watches (and plays) the code in `MKV_LIVE_CODIGO`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "só roda como filho de sistema_todo_nao_recaptura_o_som_de_outro_processo"]
    async fn visor_filho() {
        let Ok(codigo) = std::env::var("MKV_LIVE_CODIGO") else { return };
        let sessao = conectar(&codigo, 100).await.unwrap();
        tokio::time::sleep(Duration::from_secs(40)).await; // the parent kills us long before
        sessao.fechar().await;
    }

    async fn medir_sistema_todo(visor_filho: bool) {
        let mut c = audio::capture::Config::default();
        c.source = FonteAudio::Sistema.source().unwrap();
        let a = AudioSource::microphone(c).await.unwrap();
        let v = VideoSource::test_pattern(Size::new(1280, 720), FrameRate::new(60, 1).unwrap()).unwrap();
        let t = publicar(v, Some(a), Qualidade::Media, false).await.unwrap();
        let sessao = conectar(&t.codigo, 100).await.unwrap();

        let t0 = std::time::Instant::now();
        let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let coleta = {
            let (frames, mut af) = (frames.clone(), sessao.player.audio_frames());
            tokio::spawn(async move {
                while let Some(f) = af.next().await {
                    frames.lock().unwrap().push((t0.elapsed(), rms(&f.samples), f.samples.len()));
                }
            })
        };
        // With a child viewer: it joins at 1 s, after the floor window, and gets time to
        // build up the loop (if there is one) before the burst.
        let mut filho = None;
        let antes = if visor_filho {
            tokio::time::sleep(Duration::from_secs(1)).await;
            filho = Some(
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args(["assistir::tests::visor_filho", "--exact", "--ignored", "--nocapture"])
                    .env("MKV_LIVE_CODIGO", &t.codigo)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap(),
            );
            8
        } else {
            3
        };
        tokio::time::sleep(Duration::from_secs(antes)).await;

        // 0.5 s, 440 Hz, stereo f32 at 48 kHz: raw, so pw-cat needs no file header.
        let burst: Vec<u8> = (0..24_000)
            .flat_map(|i| {
                let x = 0.1 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin();
                [x, x]
            })
            .flat_map(f32::to_le_bytes)
            .collect();
        let arq = std::env::temp_dir().join(format!("mkv-live-burst-{}.raw", std::process::id()));
        std::fs::write(&arq, burst).unwrap();
        let ini = t0.elapsed();
        let st = tokio::process::Command::new("pw-cat")
            .args(["--playback", "--raw", "--format", "f32", "--rate", "48000", "--channels", "2"])
            .arg(&arq)
            .status()
            .await;
        let _ = std::fs::remove_file(&arq);
        assert!(st.unwrap().success(), "pw-cat falhou");
        let fim = t0.elapsed();
        tokio::time::sleep(Duration::from_secs(4)).await;

        coleta.abort();
        if let Some(mut f) = filho {
            let _ = f.kill().await;
        }
        t.parar().await;
        sessao.fechar().await;
        let fr = frames.lock().unwrap();
        let s = Duration::from_secs;
        // Early window: with the loop, background music is already building up a second in.
        let piso = rms_janela(&fr, Duration::from_millis(200), Duration::from_millis(800));
        let rajada = rms_janela(&fr, ini, fim);
        let cauda = rms_janela(&fr, fim + s(1), fim + s(3));
        eprintln!("piso {piso:.4}  rajada {rajada:.4}  cauda {cauda:.4}  quadros {}", fr.len());
        let linha: Vec<String> = (0..(fim.as_millis() / 500 + 9) as u64).map(|i| format!("{:.3}", rms_janela(&fr, Duration::from_millis(i * 500), Duration::from_millis(i * 500 + 500)))).collect();
        eprintln!("rms por 0,5 s (burst {:.1}-{:.1} s): {}", ini.as_secs_f32(), fim.as_secs_f32(), linha.join(" "));
        assert!(!fr.is_empty(), "nenhum áudio chegou ao espectador");
        // The small constant keeps a silent machine (floor 0) from failing on rounding.
        assert!(cauda <= 2.0 * piso + 0.002, "o som do espectador voltou para a transmissão: cauda {cauda:.4} piso {piso:.4}");
    }
}
