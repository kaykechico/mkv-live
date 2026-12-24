//! Automatic quality by what the viewer sees, and the watch that keeps the picture coming.
//! Shared with the Android crate through `#[path]`.
use iroh_live::{
    NetworkSample, Subscription,
    media::{Adaptation, Delay, Error, FrameTiming, MediaKind, Player, PlayerConfig, RemoteBroadcast, RenditionMode, SlotState, video::decode::Backend},
};
use std::{
    sync::{Arc, OnceLock, Weak, atomic::{AtomicU64, Ordering}},
    time::{Duration, Instant},
};

/// Measured: a good link stays under 150 ms, a full link or a busy CPU stays above 500 ms.
const ATRASO: Duration = Duration::from_millis(300);
/// Every picture of this span has to be late, so one Wi-Fi hiccup does not count.
const JANELA: Duration = Duration::from_millis(500);
/// Judged however long ago they came out, or a decoder too slow to fill `JANELA` would never look late.
const MIN_QUADROS: usize = 3;
/// `Adaptation::loss_step_down`: held for 500 ms it goes down one rung, and its backoff spaces the retries.
const PERDA_QUE_BAIXA: f64 = 0.10;
/// The library drops pictures for a slow link but never for a slow decoder: past this the picture jumps back to live.
const SALTO: Duration = Duration::from_millis(1500);
/// A jump lands on the newest keyframe, up to 2 s old, and needs time to show whether it helped. Doubled while it does not.
const ENTRE_SALTOS: Duration = Duration::from_secs(4);
/// The first picture comes in under 1 s on a good link; a hardware decoder that opened and gives nothing never sends it.
const SEM_QUADRO: Duration = Duration::from_secs(5);
/// Same, while another rung is on its way and a picture has been seen: a step down lets go of the picture on screen, and
/// the library gives the next one 15 s to arrive.
const NA_TROCA: Duration = Duration::from_secs(20);
/// Bits a second. The sound alone takes about 200 k (128 k of Opus in 100 packets a second), the smallest rung 2250 k:
/// above this, pictures are arriving.
const SO_SOM: u64 = 500_000;
/// Stands for the network path in what the library reads: a new number makes it forget what the link taught it.
pub(crate) static PERCURSO: AtomicU64 = AtomicU64::new(0);

fn esquecer() {
    PERCURSO.fetch_add(1, Ordering::Relaxed);
}

/// Automatic quality again. While a quality was pinned the library did not look at the link, and would come back to
/// what it knew before the pin, taking the picture down for some seconds.
pub(crate) fn voltar_ao_auto(p: &Player) {
    esquecer();
    p.set_rendition(RenditionMode::Auto);
}

/// Plays `remote`, stepping the quality down when pictures come out late (link or CPU) or packets are lost.
///
/// The library's own signal, the sender's estimate, only measures what is already being sent: on an
/// idle fast link it reads less than 720p needs and holds the viewer at 480p.
pub(crate) fn tocar(sub: &Subscription, remote: &RemoteBroadcast, config: PlayerConfig) -> Result<Arc<Player>, Error> {
    let player = Arc::new(OnceLock::<Weak<Player>>::new());
    let (visto, link, sub) = (player.clone(), sub.clone(), sub.clone());
    remote.set_network(move || {
        let link = link.serving_link().map(|l| l.sample).unwrap_or_default();
        let Some(p) = visto.get().and_then(Weak::upgrade) else { return sinal(link, false, None) };
        sinal(link, atraso(&p.timeline(), Instant::now()).is_some_and(|a| a > ATRASO), teto(&p))
    });
    let latencia = config.latency;
    let mut ritmo = Adaptation::default();
    // Measured after a 4 s dip: 22 s at 480p with the default 4 s, which every failed try multiplies by 4.
    ritmo.upgrade_hold = Duration::from_secs(2);
    let p = Arc::new(remote.play(config.with_adaptation(ritmo))?);
    let _ = player.set(Arc::downgrade(&p));
    tokio::spawn(vigiar(Arc::downgrade(&p), sub, latencia));
    Ok(p)
}

/// What the library's step-down logic reads. `teto` stands in for its estimate, see `tocar`.
fn sinal(mut link: NetworkSample, atrasado: bool, teto: Option<u64>) -> NetworkSample {
    link.delivery = teto;
    // A new path erases what the failed tries taught, and iroh swaps IPv4 for IPv6 on a 5 ms better ping: its own
    // counter is not passed on.
    link.path_generation = PERCURSO.load(Ordering::Relaxed);
    if atrasado {
        link.loss = Some(link.loss.unwrap_or(0.0).max(PERDA_QUE_BAIXA));
    }
    link
}

/// Room for one rung above the one on screen, so a step up never skips one.
fn teto(p: &Player) -> Option<u64> {
    let atual = p.status().borrow().rendition.clone()?;
    let catalogo = p.broadcast().catalog();
    let catalogo = catalogo.borrow();
    let taxas: Vec<_> = catalogo.as_ref()?.video.ranked().map(|(n, c)| (n.as_str(), c.bitrate)).collect();
    degrau_acima(&taxas, &atual)
}

/// The estimate at which the rung above `atual` fits (`Adaptation::fit_ratio` is 1.25). `None` lifts the limit: `atual` is the top.
fn degrau_acima(taxas: &[(&str, Option<u64>)], atual: &str) -> Option<u64> {
    let taxa = taxas.iter().find(|(n, _)| *n == atual)?.1;
    taxas.iter().filter_map(|(_, t)| *t).filter(|t| Some(*t) > taxa).min().map(|t| t * 5 / 4 + 1)
}

/// How late the newest pictures come out, by the least late of them. A decoder may wait for the next two pictures before
/// it gives one out, so that much does not count. `None` when there is nothing to judge: the source stopped, too few pictures.
///
/// Lateness counts from the fastest arrival still in the log (about 8 s), so the clocks of the two PCs do not matter.
// shortcut: a decoder that holds 11 or more pictures at 30 fps, or 8 of a still screen (20 a second), always looks late, subtract its own holding time if one shows up.
pub(crate) fn atraso(quadros: &[FrameTiming], agora: Instant) -> Option<Duration> {
    let video: Vec<_> = quadros.iter().filter(|q| q.kind == MediaKind::Video).collect();
    let recentes = video.iter().rev().take_while(|q| agora.saturating_duration_since(q.decoded) < JANELA).count();
    let Some((antes, novos)) = video.len().checked_sub(recentes.max(MIN_QUADROS)).map(|i| video.split_at(i)) else { return None };
    let (zero, ultimo) = (antes.first().unwrap_or(&novos[0]).decoded, novos[novos.len() - 1]);
    let retidos = ultimo.pts.saturating_sub(novos[novos.len() - MIN_QUADROS].pts);
    if retidos >= JANELA || agora.saturating_duration_since(ultimo.decoded) > 2 * JANELA {
        return None;
    }
    let desde = |t: Instant| t.saturating_duration_since(zero).as_secs_f64() - zero.saturating_duration_since(t).as_secs_f64();
    let base = video.iter().map(|q| desde(q.arrived.unwrap_or(q.decoded)) - q.pts.as_secs_f64()).fold(f64::MAX, f64::min);
    let menor = novos.iter().map(|q| desde(q.decoded) - q.pts.as_secs_f64() - base).fold(f64::MAX, f64::min);
    Some(Duration::from_secs_f64(menor.max(0.0)).saturating_sub(retidos))
}

#[derive(Debug, PartialEq)]
enum Acao {
    AoVivo,
    Software,
}

/// Whether the player's video failure is the decoder's own. The library gives up after 15 s without a picture with the
/// same kind of error, which a still source (a minimized window) causes, and it asks again by itself.
// shortcut: told apart by the words of the pinned iroh-live revision, check them when bumping it.
fn decodificador_falhou(e: &Error) -> bool {
    matches!(e, Error::Decoder { .. } | Error::NoDecoder { .. }) && !format!("{e:#}").contains("did not produce a picture")
}

/// What `vigiar` remembers from one look at the player to the next.
struct Vigia {
    salto: Instant,
    espera: Duration,
    /// On the software decoder, until the player closes.
    processador: bool,
    /// When the newest picture seen was decoded.
    quadro: Option<Instant>,
    /// The last look with a new picture, or with too little traffic for one to be expected.
    vivo: Instant,
}

impl Vigia {
    fn new(agora: Instant) -> Self {
        Self { salto: agora, espera: ENTRE_SALTOS, processador: false, quadro: None, vivo: agora }
    }

    /// `quadro`: when the newest picture now in the log was decoded. `trafego`: bits received a second.
    /// `falhou`: the decoder did not open, or gave up. `trocando`: another rung is being opened.
    // shortcut: a decoder that stops without an error while the picture takes less than `SO_SOM` (a still screen) stays
    // until the source moves, count the video's own bytes if the library ever gives them.
    // shortcut: once on the software decoder it stays until the next connection, try the hardware again if the viewer's
    // CPU suffers.
    fn ver(&mut self, agora: Instant, atraso: Option<Duration>, quadro: Option<Instant>, trafego: u64, falhou: bool, trocando: bool) -> Option<Acao> {
        let novo = quadro > self.quadro;
        self.quadro = self.quadro.max(quadro);
        if novo || trafego <= SO_SOM {
            self.vivo = agora;
        }
        let prazo = if trocando && self.quadro.is_some() { NA_TROCA } else { SEM_QUADRO };
        if !self.processador && (falhou || agora - self.vivo > prazo) {
            self.processador = true;
            return Some(Acao::Software);
        }
        // Not measured says nothing about the last jump: only a good measure gives the short wait back.
        let atraso = atraso?;
        if atraso <= SALTO {
            self.espera = ENTRE_SALTOS;
        } else if agora - self.salto > self.espera {
            (self.salto, self.espera) = (agora, 2 * self.espera);
            return Some(Acao::AoVivo);
        }
        None
    }
}

/// Keeps the picture coming for as long as the player lives: back to live when it falls far behind, and to the software
/// decoder when the hardware one opens but gives no picture, stops giving it, or dies.
async fn vigiar(player: Weak<Player>, sub: Subscription, latencia: Delay) {
    let (mut vigia, mut passo) = (Vigia::new(Instant::now()), false);
    loop {
        tokio::time::sleep(JANELA).await;
        let Some(p) = player.upgrade() else { return };
        let (quadros, agora) = (p.timeline(), Instant::now());
        let quadro = quadros.iter().filter(|q| q.kind == MediaKind::Video).map(|q| q.decoded).max();
        let trafego = sub.serving_link().and_then(|l| l.sample.throughput).unwrap_or(0);
        // Any other error is the network's, and the library tries again by itself.
        let (falhou, trocando) = {
            let status = p.status();
            let status = status.borrow();
            (matches!(&status.video, SlotState::Failed(e) if decodificador_falhou(e)), status.switching_to.is_some())
        };
        match vigia.ver(agora, atraso(&quadros, agora), quadro, trafego, falhou, trocando) {
            Some(Acao::AoVivo) => {
                passo = !passo;
                // Any new floor opens a new decoder on the newest keyframe; 1 ms is the smallest difference that counts.
                let min = latencia.min.map(|m| m + Duration::from_millis(u64::from(passo)));
                let _ = p.set_latency(Delay { min, ..latencia });
            }
            Some(Acao::Software) => p.set_decoder(Backend::Software),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// 3 s at 60 fps, see `fila_a`.
    fn fila(chega: impl Fn(u64) -> u64, sai: impl Fn(u64) -> u64) -> bool {
        fila_a(16_667, Duration::ZERO, chega, sai).is_some_and(|a| a > ATRASO)
    }

    /// 180 pictures, one every `passo` µs; picture `n` arrives `chega(n)` ms and comes out `sai(n)` ms after its capture.
    /// Judged `depois` the last one came out.
    fn fila_a(passo: u64, depois: Duration, chega: impl Fn(u64) -> u64, sai: impl Fn(u64) -> u64) -> Option<Duration> {
        let t0 = Instant::now();
        let quadros: Vec<_> = (0..180)
            .map(|n| {
                let pts = Duration::from_micros(n * passo);
                let decoded = t0 + pts + MS(sai(n));
                FrameTiming { kind: MediaKind::Video, pts: pts + MS(9_000), arrived: Some(t0 + pts + MS(chega(n))), decoded, presented: decoded }
            })
            .collect();
        atraso(&quadros, quadros.last().unwrap().decoded + depois)
    }

    #[test]
    fn so_atraso_mantido_conta() {
        assert_eq!(atraso(&[], Instant::now()), None);
        assert!(!fila(|_| 20, |_| 140), "rede boa");
        assert!(!fila(|n| if n == 170 { 600 } else { 20 }, |n| if n == 170 { 610 } else { 40 }), "um soluço");
        assert!(fila(|n| 20 + n * 5, |n| 40 + n * 5), "rede cheia");
        assert!(fila(|_| 20, |n| 40 + n * 5), "CPU lenta: chega na hora, sai atrasado");
        // Android's decoder can hold a picture until the next one arrives.
        assert_eq!(fila_a(400_000, Duration::ZERO, |_| 20, |_| 420), None, "tela quase parada");
        assert!(fila_a(50_000, Duration::ZERO, |_| 20, |_| 340).unwrap() < ATRASO, "tela parada, 20 repetições por segundo e seis retidas");
        assert!(fila_a(50_000, Duration::ZERO, |_| 20, |n| 40 + n * 5).unwrap() > ATRASO, "tela parada e atraso crescendo");
        assert!(fila_a(166_667, Duration::ZERO, |_| 20, |_| 353).unwrap() < ATRASO, "6 quadros por segundo e dois retidos");
        assert!(fila_a(166_667, Duration::ZERO, |_| 20, |n| 40 + n * 10).unwrap() > ATRASO, "6 quadros por segundo e atraso crescendo");
    }

    /// One look at the player: lateness in ms, the newest picture (ms from the opening), bits received a second, decoder
    /// failed, a switch of rung in flight.
    #[derive(Clone, Copy)]
    struct Olhada(u64, Option<u64>, u64, bool, bool);

    const VIDEO: u64 = 5_000_000;
    const SOM: u64 = 200_000;
    const SEM_MEDIDA: u64 = u64::MAX;

    /// What `Vigia::ver` answers every `JANELA` from the opening on, for `ate` seconds.
    fn vigia(olhar: impl Fn(u64) -> Olhada, ate: u64) -> Vec<(u64, Acao)> {
        let t0 = Instant::now();
        let mut v = Vigia::new(t0);
        (1..=ate * 2)
            .filter_map(|n| {
                let Olhada(atraso, quadro, trafego, falhou, trocando) = olhar(n * 500);
                v.ver(t0 + n as u32 * JANELA, (atraso != SEM_MEDIDA).then(|| MS(atraso)), quadro.map(|q| t0 + MS(q)), trafego, falhou, trocando).map(|a| (n * 500, a))
            })
            .collect()
    }

    #[test]
    fn decodificador_que_falha_vai_para_o_processador_na_hora_e_fica() {
        assert_eq!(vigia(|t| Olhada(0, Some(t.min(9_000)), if t > 9_000 { SOM } else { VIDEO }, t == 9_000 || t > 20_000, false), 60), [(9_000, Acao::Software)]);
        assert_eq!(vigia(|t| Olhada(0, None, SOM, t >= 2_000, true), 60), [(2_000, Acao::Software)]);
    }

    /// The library's own 15 s give-up is the same kind of error, and says nothing about the graphics card.
    #[test]
    fn estouro_de_prazo_da_biblioteca_nao_e_falha_do_decodificador() {
        assert!(!decodificador_falhou(&Error::decoder_msg("the decoder for 720p did not produce a picture within 15s")));
        assert!(decodificador_falhou(&Error::decoder_msg("vaapi: surface allocation failed")));
        assert!(!decodificador_falhou(&Error::catalog_msg("x")), "a rede");
    }

    /// A hardware decoder that opens and shows nothing, or stops without an error, while pictures keep arriving.
    #[test]
    fn imagem_que_nao_sai_com_trafego_vai_para_o_processador_e_fica() {
        assert_eq!(vigia(|_| Olhada(0, None, VIDEO, false, false), 60), [(5_500, Acao::Software)]);
        assert_eq!(vigia(|_| Olhada(0, None, VIDEO, false, true), 60), [(5_500, Acao::Software)], "abrindo, ainda sem imagem nenhuma");
        assert_eq!(vigia(|t| Olhada(0, Some(t.min(9_000)), VIDEO, false, false), 60), [(14_500, Acao::Software)]);
        // With sound the old pictures leave the log, and there is none to read at all.
        assert_eq!(vigia(|t| Olhada(0, (t <= 9_000).then_some(t), VIDEO, false, false), 60), [(14_500, Acao::Software)]);
        assert_eq!(vigia(|t| Olhada(0, (t > 3_000).then_some(t), VIDEO, false, false), 60), [], "a imagem veio");
    }

    /// The sender minimized the game to copy the code, or in the middle: only the sound arrives, then the picture.
    #[test]
    fn fonte_parada_nao_troca_o_decodificador() {
        assert_eq!(vigia(|_| Olhada(0, None, SOM, false, true), 90), []);
        for volta in [8_000, 70_000] {
            // The traffic comes back up to 2 s before the first picture.
            let olhar = |t: u64| Olhada(0, (t >= volta + 2_000).then_some(t), if t >= volta { VIDEO } else { SOM }, false, true);
            assert_eq!(vigia(olhar, 90), [], "volta aos {volta}");
        }
        assert_eq!(vigia(|t| Olhada(0, Some(t.min(9_000)), SOM, false, false), 60), []);
        let volta = |t: u64| if t < 70_000 { Olhada(0, Some(t.min(9_000)), SOM, false, false) } else { Olhada(0, Some(if t < 72_000 { 9_000 } else { t }), VIDEO, false, false) };
        assert_eq!(vigia(volta, 90), []);
    }

    /// A step down lets go of the picture on screen, and a slow link takes its time to bring the next one.
    #[test]
    fn troca_de_degrau_em_rede_ruim_tem_mais_prazo() {
        let olhar = |fim: u64| move |t: u64| Olhada(0, Some(if t < fim { t.min(9_000) } else { t }), VIDEO, false, t > 9_000 && t < fim);
        assert_eq!(vigia(olhar(21_000), 40), [], "12 s de troca");
        // Stuck switching again and again still ends on the processor.
        assert_eq!(vigia(olhar(100_000), 60), [(29_500, Acao::Software)]);
    }

    #[test]
    fn atraso_grande_volta_ao_vivo() {
        let com_atraso = |ms: fn(u64) -> u64| move |t| Olhada(ms(t), Some(t), VIDEO, false, false);
        assert_eq!(vigia(com_atraso(|_| 1_400), 60), []);
        // A slow CPU: each jump helps, then the lateness builds up again.
        assert_eq!(vigia(com_atraso(|t| if t % 5_000 < 2_500 { 200 } else { 1_800 }), 16), [4_500, 9_000, 13_500].map(|t| (t, Acao::AoVivo)));
        // A jump that does not help, as on a full link, waits twice as long each time.
        assert_eq!(vigia(com_atraso(|_| 3_000), 70), [4_500, 13_000, 29_500, 62_000].map(|t| (t, Acao::AoVivo)));
    }

    /// A stuttering link: right after each jump the picture stands still and nothing can be measured.
    #[test]
    fn sem_medida_nao_zera_o_intervalo() {
        let engasgo = |t| Olhada(if t % 5_000 < 1_500 { SEM_MEDIDA } else { 3_000 }, Some(t), VIDEO, false, false);
        assert_eq!(vigia(engasgo, 70), [4_500, 13_000, 29_500, 62_000].map(|t| (t, Acao::AoVivo)));
    }

    /// Measured with a busy CPU: 2 or 3 pictures a second came out, too few to be judged by time, and 1080p stayed for 27 s.
    #[test]
    fn decodificador_a_3_por_segundo_conta() {
        assert!(fila(|_| 20, |n| 40 + n * 317));
        // The last pictures before a pause may have been late; the pause itself is not.
        assert_eq!(fila_a(16_667, MS(5_000), |_| 20, |n| 40 + n * 317), None, "fonte pausada");
    }

    #[test]
    fn estimativa_do_transmissor_nao_limita() {
        let link = NetworkSample { delivery: Some(1), loss: Some(0.02), path_generation: u64::MAX, ..Default::default() };
        let bom = sinal(link, false, None);
        assert_eq!((bom.delivery, bom.loss), (None, Some(0.02)));
        // iroh's own counter is not passed on; only going back to Auto makes a new one.
        assert_ne!(bom.path_generation, u64::MAX);
        esquecer();
        assert!(sinal(link, false, None).path_generation > bom.path_generation);
        assert_eq!(sinal(link, true, None).loss, Some(0.10));
    }

    #[test]
    fn sobe_um_degrau_por_vez() {
        let taxas = [("1080p", Some(10_000)), ("720p", Some(6_000)), ("480p", Some(2_250))];
        let cabe = |atual| {
            let teto = degrau_acima(&taxas, atual);
            taxas.iter().filter(|(_, t)| teto.is_none_or(|teto| t.unwrap() as f64 * Adaptation::default().fit_ratio <= teto as f64)).count()
        };
        // 480p may go to 720p but not straight to 1080p.
        assert_eq!((cabe("480p"), cabe("720p"), cabe("1080p")), (2, 3, 3));
        assert_eq!(degrau_acima(&taxas, "sumiu"), None);
        // The ladder is by rate, whatever order the catalog gives while the rungs are rebuilt.
        assert_eq!(degrau_acima(&[("1080p", Some(10_000)), ("480p", Some(2_250)), ("720p", Some(6_000))], "720p"), Some(12_501));
    }
}
