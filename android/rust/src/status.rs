//! Pure pieces of the Android bridge, with no dependency so a host `rustc --test` runs them.

use std::time::Duration;

/// What the person reads for a code that does not parse, has no token, or is refused. The desktop shows the same text.
pub(crate) const CODIGO_INVALIDO: &str = "Código inválido. Confira se copiou o código inteiro.";

/// What the person reads when the transport to the transmitter fails, as on the desktop.
pub(crate) const SEM_RESPOSTA: &str =
    "Sem resposta do transmissor. Confira sua internet e se ele ainda está transmitindo.";

/// This app's file in a release: the name the updater asks the signed manifest for.
pub(crate) const APK_DO_LANCAMENTO: &str = "mkv-live-android-arm64.apk";

// What `downloadUpdate` answers, as in `IrohBridge.kt`.
pub(crate) const DOWNLOAD_DONE: i32 = 0;
pub(crate) const DOWNLOAD_FAILED: i32 = 1;
pub(crate) const DOWNLOAD_NO_SPACE: i32 = 2;

/// The answer for a download that failed, `disk` being the file error when there is one.
pub(crate) fn download_failure(disk: Option<std::io::ErrorKind>) -> i32 {
    if disk == Some(std::io::ErrorKind::StorageFull) {
        DOWNLOAD_NO_SPACE
    } else {
        DOWNLOAD_FAILED
    }
}

/// Log targets and levels the app wants in logcat.
///
/// The broadcast path is the secret. `moq_ext_player::remote` opens an info span
/// `remote{path=..}` that would prefix every line below it, so that target stays at
/// warn and the span is never created. `iroh_live_node` and `moq_net` log the path
/// at debug and info, so they stay at warn and error. The targets that are off print
/// the path at error, as on the desktop. The more specific directive wins over the
/// shorter prefix.
pub(crate) const LOGCAT_FILTER: &str = "\
    warn,\
    iroh=info,\
    iroh_live=info,\
    iroh_live_node=warn,\
    iroh_live_android=debug,\
    moq_ext_player=info,\
    moq_ext_player::remote=warn,\
    moq_video=info,\
    moq_audio=info,\
    moq_net=error,\
    moq_net::lite::publisher=off,\
    moq_net::ietf::session=off,\
    moq_mux::source=off,\
    hang=info,\
    cpal=info";

/// Hides every secret in `text`: the code, the path and the token are the broadcast's key.
///
/// Upstream errors embed the path (`no link can reach {path}`), so this runs on
/// every error text before it reaches logcat.
pub(crate) fn redact(mut text: String, secrets: &[&str]) -> String {
    let mut secrets: Vec<&str> = secrets.iter().copied().filter(|s| !s.is_empty()).collect();
    // Longest first: one inside another would leave the rest of the longer one in the text.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secrets {
        text = text.replace(secret, "<redacted>");
    }
    text
}

/// The codes a pasted text may hold, the one to try first first, cleaned as the desktop's `parse_codigo` does:
/// only visible ASCII, one code per `ilv1:` from the last one back, cut after the random name.
///
/// The first that parses is the code: an older one quoted above it, or "ilv1:" mentioned in the talk, is not.
pub(crate) fn code_candidates(pasted: &str) -> Vec<String> {
    // Pasted from a chat: spaces, line breaks and invisible characters in the middle, talk around it.
    let pasted: String = pasted.chars().filter(char::is_ascii_graphic).collect();
    pasted
        .to_ascii_lowercase()
        .rmatch_indices("ilv1:")
        .map(|(start, _)| {
            let code = &pasted[start..];
            // What follows the random name is talk too.
            let end = code.find("mkv-live-").and_then(|at| {
                let hex = at + "mkv-live-".len();
                let random = code.get(hex..hex + 32)?;
                random
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
                    .then_some(hex + 32)
            });
            code[..end.unwrap_or(code.len())].to_string()
        })
        .collect()
}

/// A panic for logcat: where it happened, and its message with the secrets hidden,
/// left out when they cannot be read (`None`).
pub(crate) fn panic_line(location: &str, message: &str, secrets: Option<&[&str]>) -> String {
    match secrets {
        Some(secrets) => format!(
            "panic at {location}: {}",
            redact(message.to_string(), secrets)
        ),
        None => format!("panic at {location}"),
    }
}

/// Whether the broadcast is still playing, and how it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Live,
    /// The transmitter stopped.
    Ended,
    /// The picture was already frozen when it closed: the connection dropped.
    Lost,
}

/// A normal end closes ~4 s after the last frame (the library waits 3 s for another route);
/// a dropped link only after the idle timeout, ~38 s. Same rule on the desktop (`SILENCIO_DE_QUEDA`).
const LOST_AFTER: Duration = Duration::from_secs(10);

/// How the broadcast stands, given whether it closed and the age of the last frame.
pub(crate) fn end_state(closed: bool, idle: Duration) -> End {
    match closed {
        false => End::Live,
        true if idle >= LOST_AFTER => End::Lost,
        true => End::Ended,
    }
}

/// What the strip says about the sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sound {
    On,
    /// No speaker, or no audio in the catalog (never published, or it died).
    Mute,
    /// There is sound to play and a speaker, and the player failed.
    Failed,
}

/// `audio_renditions` is `None` until the catalog arrives.
pub(crate) fn sound(has_output: bool, audio_renditions: Option<usize>, failed: bool) -> Sound {
    if !has_output || audio_renditions == Some(0) {
        Sound::Mute
    } else if failed {
        Sound::Failed
    } else {
        Sound::On
    }
}

/// The text `getStatusLine` returns: exactly 6 lines separated by `\n`, which Kotlin parses by position.
///
/// 1. `live`, `ended` or `lost`.
/// 2. The rendition on screen by its short name, empty until video arrives.
/// 3. `direct <ms>` or `relayed`, empty until the link has a reading.
/// 4. `audio`, `mute` or `failed`, see [`Sound`].
/// 5. Milliseconds since the last new video frame (or since the session opened, before the first).
/// 6. `ok`, or `failed` when the player's video slot failed.
pub(crate) fn status_text(
    end: End,
    rendition: &str,
    link: Option<(bool, Duration)>,
    sound: Sound,
    idle: Duration,
    video_failed: bool,
) -> String {
    let link = match link {
        Some((false, rtt)) => format!("direct {}", (rtt.as_secs_f64() * 1000.0).round() as u64),
        Some((true, _)) => "relayed".to_string(),
        None => String::new(),
    };
    format!(
        "{}\n{rendition}\n{link}\n{}\n{}\n{}",
        match end {
            End::Live => "live",
            End::Ended => "ended",
            End::Lost => "lost",
        },
        match sound {
            Sound::On => "audio",
            Sound::Mute => "mute",
            Sound::Failed => "failed",
        },
        idle.as_millis(),
        if video_failed { "failed" } else { "ok" },
    )
}

/// The library renames a rebuilt rung `1080p` to `1080p/1`: the person only sees `1080p`.
pub(crate) fn short_name(name: &str) -> &str {
    name.split_once('/').map_or(name, |(short, _)| short)
}

/// A name from the transmitter with a line break would break the lines Kotlin parses.
fn is_clean(name: &str) -> bool {
    !name.chars().any(char::is_control)
}

/// [`short_name`] cut to the 16 characters the desktop shows, or empty for a name with control characters.
pub(crate) fn shown_name(name: &str) -> &str {
    if !is_clean(name) {
        return "";
    }
    let short = short_name(name);
    short
        .char_indices()
        .nth(16)
        .map_or(short, |(end, _)| &short[..end])
}

/// The names worth keeping of a catalog the other side wrote, as on the desktop: it could hold thousands, or very long
/// ones.
fn limited<'a>(names: impl Iterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
    names.filter(|name| name.len() <= 64).take(8)
}

/// The short names of the list, without repeats, in the order given.
pub(crate) fn short_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut short = Vec::new();
    for name in limited(names).map(shown_name) {
        if !name.is_empty() && !short.contains(&name) {
            short.push(name);
        }
    }
    short
}

/// A quality the person pinned, followed through renames.
#[derive(Debug)]
pub(crate) struct Pin {
    short: String,
    /// The catalog name the player was last told, `None` until the catalog lists the rung.
    full: Option<String>,
}

impl Pin {
    pub(crate) fn new(short: impl Into<String>) -> Self {
        Self {
            short: short.into(),
            full: None,
        }
    }

    /// Returns the name to tell the player when the catalog `names` carry a new one.
    pub(crate) fn follow<'a>(&mut self, names: impl Iterator<Item = &'a str>) -> Option<String> {
        // The highest `/n` is the newest.
        let newest = limited(names)
            .filter(|name| shown_name(name) == self.short)
            .max_by_key(|name| {
                name.split_once('/')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
                    .unwrap_or(0)
            })?;
        if self.full.as_deref() == Some(newest) {
            return None;
        }
        self.full = Some(newest.to_string());
        self.full.clone()
    }
}

/// The YUV to RGB matrix for the NV12 shader, column-major for `glUniformMatrix3fv`.
///
/// It multiplies `(y, u, v)` after the shader has expanded limited range and centred the chroma,
/// so only the coefficients differ between BT.601 and BT.709 (R from V is 1.402 and 1.5748).
pub(crate) fn matriz_yuv(bt709: bool) -> [f32; 9] {
    // (R from V, G from U, G from V, B from U)
    let (rv, gu, gv, bu) = if bt709 {
        (1.5748, -0.187324, -0.468124, 1.8556)
    } else {
        (1.402, -0.344136, -0.714136, 1.772)
    };
    [1.0, 1.0, 1.0, 0.0, gu, bu, rv, gv, 0.0]
}

/// Returns the centered `(x, y, w, h)` viewport that keeps the video's aspect ratio.
pub(crate) fn letterbox_viewport(
    surface_width: i32,
    surface_height: i32,
    video_width: u32,
    video_height: u32,
) -> (i32, i32, i32, i32) {
    if surface_width <= 0 || surface_height <= 0 || video_width == 0 || video_height == 0 {
        return (0, 0, surface_width.max(1), surface_height.max(1));
    }
    let video_aspect = video_width as f32 / video_height as f32;
    let surface_aspect = surface_width as f32 / surface_height as f32;
    if video_aspect > surface_aspect {
        // Wider than the surface: bars above and below.
        let height = (surface_width as f32 / video_aspect) as i32;
        (0, (surface_height - height) / 2, surface_width, height)
    } else {
        // Taller than the surface: bars left and right.
        let width = (surface_height as f32 * video_aspect) as i32;
        ((surface_width - width) / 2, 0, width, surface_height)
    }
}

/// The `u_crop` of a picture that fills its texture: `(scale x, scale y, offset x, offset y)`.
pub(crate) const FULL_PICTURE: [f32; 4] = [1.0, 1.0, 0.0, 0.0];

/// The `u_crop` that samples only the `width` x `height` picture at `(left, top)` of a buffer.
///
/// Row 0 of the texture is the top of the picture. A side with padding beside it is pulled in by
/// one texel, so linear filtering of luma and of the half-size chroma never reads the padding.
pub(crate) fn uv_crop(
    buffer: (u32, u32),
    (left, top): (u32, u32),
    (width, height): (u32, u32),
) -> [f32; 4] {
    let axis = |total: u32, start: u32, len: u32| {
        if total == 0 || len == 0 {
            return (1.0, 0.0);
        }
        let from = start + u32::from(start > 0);
        let to = (start + len).min(total) - u32::from(start + len < total);
        (
            to.saturating_sub(from) as f32 / total as f32,
            from as f32 / total as f32,
        )
    };
    let (sx, ox) = axis(buffer.0, left, width);
    let (sy, oy) = axis(buffer.1, top, height);
    [sx, sy, ox, oy]
}

/// What one draw attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Draw {
    Drawn,
    Failed,
    /// The EGL context is gone, and only a new renderer draws again.
    ContextLost,
}

// What `renderNextFrame` returns; `IrohBridge.kt` has the same numbers.
pub(crate) const RENDER_IDLE: i32 = 0;
pub(crate) const RENDER_DREW: i32 = 1;
pub(crate) const RENDER_FAILED: i32 = 2;
pub(crate) const RENDER_REINIT: i32 = 3;
pub(crate) const RENDER_BROKEN: i32 = 4;

/// This many failed draws in a row, and the video is given up.
const MAX_DRAW_FAILURES: u32 = 60;

/// Counts failures in a row in `failures`, and returns the code for Kotlin.
pub(crate) fn render_code(failures: &mut u32, draw: Draw) -> i32 {
    if draw == Draw::Drawn {
        *failures = 0;
        return RENDER_DREW;
    }
    *failures = failures.saturating_add(1);
    if *failures >= MAX_DRAW_FAILURES {
        RENDER_BROKEN
    } else if draw == Draw::ContextLost {
        RENDER_REINIT
    } else {
        RENDER_FAILED
    }
}

/// What the `glGetError` code read after binding a frame means for the draw.
pub(crate) fn gl_outcome(error: u32) -> Draw {
    match error {
        0 => Draw::Drawn,
        // GL_CONTEXT_LOST
        0x0507 => Draw::ContextLost,
        _ => Draw::Failed,
    }
}

/// The newest connect attempt's task, and how far attempts were cancelled.
///
/// `register` and `cancel` hand back the task the caller must abort.
#[derive(Debug)]
pub(crate) struct Attempts<H> {
    current: Option<(i64, H)>,
    cancelled: i64,
}

impl<H> Attempts<H> {
    pub(crate) const fn new() -> Self {
        Self {
            current: None,
            cancelled: 0,
        }
    }

    /// Stores `task` and returns the older one, or returns `task` itself when
    /// its attempt was cancelled already or a newer one is running.
    pub(crate) fn register(&mut self, attempt: i64, task: H) -> Option<H> {
        let newer = matches!(&self.current, Some((current, _)) if *current > attempt);
        if newer || attempt <= self.cancelled {
            return Some(task);
        }
        self.current.replace((attempt, task)).map(|(_, old)| old)
    }

    /// Cancels `attempt` and every older one, registered or still to come.
    pub(crate) fn cancel(&mut self, attempt: i64) -> Option<H> {
        self.cancelled = self.cancelled.max(attempt);
        match &self.current {
            Some((current, _)) if *current <= attempt => self.current.take().map(|(_, task)| task),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn status_seis_linhas() {
        assert_eq!(
            status_text(
                End::Live,
                "720p",
                Some((false, Duration::from_micros(14_600))),
                Sound::Mute,
                MS(3200),
                false
            ),
            "live\n720p\ndirect 15\nmute\n3200\nok"
        );
        assert_eq!(
            status_text(End::Ended, "", None, Sound::On, Duration::ZERO, false),
            "ended\n\n\naudio\n0\nok"
        );
        let broken = status_text(End::Live, "", None, Sound::Failed, MS(1), true);
        assert_eq!(broken.lines().nth(3), Some("failed"));
        assert_eq!(broken.lines().nth(5), Some("failed"));
        let lost = status_text(End::Lost, "1080p", Some((true, MS(40))), Sound::On, MS(1), false);
        assert_eq!(lost.lines().next(), Some("lost"));
        assert_eq!(lost.lines().nth(2), Some("relayed"));
    }

    #[test]
    fn fim_por_queda_so_com_imagem_parada() {
        assert_eq!(end_state(false, MS(9000)), End::Live);
        assert_eq!(end_state(true, MS(9999)), End::Ended);
        assert_eq!(end_state(true, MS(10_000)), End::Lost);
    }

    #[test]
    fn sem_som() {
        assert_eq!(sound(true, None, false), Sound::On);
        assert_eq!(sound(true, Some(1), false), Sound::On);
        assert_eq!(sound(false, Some(1), false), Sound::Mute);
        assert_eq!(sound(true, Some(0), false), Sound::Mute);
        assert_eq!(sound(true, Some(1), true), Sound::Failed);
        // Nothing to fail: no speaker or nothing published.
        assert_eq!(sound(true, Some(0), true), Sound::Mute);
    }

    #[test]
    fn nomes_curtos_sem_repetir_e_sem_controle() {
        assert_eq!(short_name("1080p/1"), "1080p");
        assert_eq!(short_name("720p"), "720p");
        let names = ["1080p", "1080p/1", "720p/2", "4\nlive", "480p"];
        assert_eq!(short_names(names.into_iter()), ["1080p", "720p", "480p"]);
        assert_eq!(shown_name("1080p/3"), "1080p");
        assert_eq!(shown_name("a\tb"), "");
    }

    #[test]
    fn lista_de_qualidades_do_outro_lado_tem_limite() {
        let mut names = vec!["x".repeat(65), "y".repeat(64)];
        names.extend((0..100).map(|i| format!("{i}p")));
        let short = short_names(names.iter().map(String::as_str));
        // The 65 byte name is out, then 8 names, each cut to 16 characters.
        assert_eq!(short.len(), 8);
        assert_eq!(
            (short[0], short[1], short[7]),
            ("yyyyyyyyyyyyyyyy", "0p", "6p")
        );
        assert_eq!(shown_name(&"ç".repeat(40)), "ç".repeat(16));
        // A pin made by what is on screen still finds the catalog's own name.
        let mut pin = Pin::new(short[0]);
        assert_eq!(pin.follow(names.iter().map(String::as_str)), Some(names[1].clone()));
        // A name past the limit is not followed.
        assert_eq!(Pin::new("99p").follow(names.iter().map(String::as_str)), None);
    }

    /// The code `connect` would take, when only the codes in `good` open as tickets.
    fn picked(pasted: &str, good: &[&str]) -> Option<String> {
        // "ilv1:" opens in either case.
        code_candidates(pasted)
            .into_iter()
            .find(|c| good.iter().any(|g| c[5..] == g[5..]))
    }

    fn code(hex: char) -> String {
        let random = hex.to_string().repeat(32);
        format!("ilv1:AbC/live/abc/mkv-live-{random}")
    }

    // The cases of the desktop's `parse_codigo`.
    #[test]
    fn codigo_com_texto_em_volta() {
        let good = code('a');
        let (a, b) = good.split_at(good.len() - 10);
        for pasted in [
            format!("  {good}\n"),
            format!("{a}\n{b}"),
            format!("{a} {b}"),
            format!("entra aí: {good}"),
            format!("\"{good}\""),
            format!("{good}."),
            format!("ó o código → {good} ← é esse, vem çá"),
            format!("Código: {a}\n{b}, entra!"),
            good.replacen("ilv1:", "ILV1:", 1) + ".",
        ] {
            let got = picked(&pasted, &[&good]).map(|c| c[5..].to_string());
            assert_eq!(got.as_deref(), Some(&good[5..]), "{pasted}");
        }
        for cut in [
            &good[..good.len() / 2],
            "entra aí: ilv1:abc",
            "mkv-live-0123456789abcdef0123456789abcdef",
            "",
        ] {
            assert_eq!(picked(cut, &[&good]), None, "{cut}");
        }
        // Fewer than 32 hex before a multi-byte character: no slicing inside it.
        let short = format!("ilv1:x/mkv-live-{}ç{}", "a".repeat(31), "a".repeat(5));
        assert_eq!(picked(&short, &[&good]), None);
    }

    #[test]
    fn vale_o_ultimo_codigo_que_presta() {
        let (old, new) = (code('1'), code('2'));
        let (a, b) = new.split_at(20);
        for pasted in [
            format!("o de ontem era {old}, o de hoje é {new}"),
            format!("o código ilv1: é esse: {new}"),
            format!("{new} (começa com ilv1:)"),
            format!("{a}\u{200b}{b}"),
            format!("\u{feff}{new}\u{200e}"),
            // As Kotlin hands them over: only visible ASCII is left.
            format!("odeontemera{old},odehoje{new}"),
            format!("\"{new}\""),
            format!("{new}(comeacomilv1:)"),
        ] {
            assert_eq!(
                picked(&pasted, &[&old, &new]),
                Some(new.clone()),
                "{pasted}"
            );
        }
        // The newer one does not open: the older one quoted above it is still there to try.
        assert_eq!(
            picked(&format!("{old} {new}"), &[&old]),
            Some(old.clone())
        );
        assert_eq!(picked("ilv1: ilv1:", &[&new]), None);
    }

    #[test]
    fn qualidade_fixada_segue_o_nome_novo() {
        let mut pin = Pin::new("1080p");
        // The catalog is not there yet: nothing to set.
        assert_eq!(pin.follow(std::iter::empty()), None);
        assert_eq!(pin.follow(["1080p", "720p"].into_iter()), Some("1080p".to_string()));
        assert_eq!(pin.follow(["1080p", "720p"].into_iter()), None);
        assert_eq!(pin.follow(["720p", "1080p/1"].into_iter()), Some("1080p/1".to_string()));
        // Gone for a moment while it is rebuilt: the pin stays.
        assert_eq!(pin.follow(["720p"].into_iter()), None);
        // Old and new listed together: the newest one.
        assert_eq!(pin.follow(["1080p/10", "1080p/9"].into_iter()), Some("1080p/10".to_string()));
        assert_eq!(pin.follow(["1080p\n/11"].into_iter()), None);
    }

    /// A release publishing the APK under another name would leave the updater asking for nothing.
    #[test]
    fn o_apk_procurado_e_o_que_o_build_publica() {
        let build = include_str!("../../../scripts/build-android.sh");
        let publica = format!("app-release.apk dist/{APK_DO_LANCAMENTO}");
        assert!(build.lines().any(|l| l.ends_with(&publica)), "{publica}");
    }

    /// `lib.rs` only builds for Android, so what its endpoint looks ids up with is read from the source.
    #[test]
    fn o_endpoint_so_busca_por_pkarr() {
        let lib = include_str!("lib.rs");
        let bind = lib.split("async fn bind_node").nth(1).unwrap().split("\n}").next().unwrap();
        let buscas: Vec<_> = bind.lines().map(str::trim).filter(|l| l.contains("address_lookup")).collect();
        assert_eq!(
            buscas,
            [
                ".clear_address_lookup()",
                ".address_lookup(PkarrPublisher::n0_dns())",
                ".address_lookup(PkarrResolver::n0_dns())",
            ]
        );
        // No other endpoint is built.
        assert_eq!(lib.matches(".bind()").count(), 1);
    }

    #[test]
    fn disco_cheio_tem_resposta_propria() {
        use std::io::ErrorKind;
        assert_eq!(download_failure(Some(ErrorKind::StorageFull)), DOWNLOAD_NO_SPACE);
        assert_eq!(download_failure(Some(ErrorKind::PermissionDenied)), DOWNLOAD_FAILED);
        assert_eq!(download_failure(None), DOWNLOAD_FAILED);
    }

    #[test]
    fn redact_esconde_o_segredo() {
        let text = redact(
            format!("{CODIGO_INVALIDO} {SEM_RESPOSTA} no link to live/abc"),
            &["live/abc", ""],
        );
        assert!(text.ends_with("no link to <redacted>"));
        assert!(text.starts_with("Código inválido"));
        // A piece of the talk seen first must not leave the rest of the code in the text.
        assert_eq!(
            redact("bad ilv1:abc".to_string(), &["ilv1:", "ilv1:abc"]),
            "bad <redacted>"
        );
    }

    #[test]
    fn panico_nao_vaza_o_codigo() {
        let secrets = ["ilv1:abc", "live/xyz"];
        assert_eq!(
            panic_line("a.rs:1:2", "bad live/xyz in ilv1:abc", Some(&secrets)),
            "panic at a.rs:1:2: bad <redacted> in <redacted>"
        );
        // Secrets that cannot be read: the message stays out.
        assert_eq!(panic_line("a.rs:1:2", "bad live/xyz", None), "panic at a.rs:1:2");
    }

    #[test]
    fn filtro_nao_cria_o_span_com_o_path() {
        assert!(
            LOGCAT_FILTER
                .split(',')
                .any(|d| d == "moq_ext_player::remote=warn")
        );
        assert!(!LOGCAT_FILTER.contains("oboe"));
        // These print the path, token included, at ERROR.
        for alvo in ["moq_net::lite::publisher", "moq_net::ietf::session", "moq_mux::source"] {
            let desligado = format!("{alvo}=off");
            assert!(LOGCAT_FILTER.split(',').any(|d| d == desligado), "{alvo}");
        }
    }

    #[test]
    fn matriz_709_difere_de_601() {
        let (m601, m709) = (matriz_yuv(false), matriz_yuv(true));
        assert_ne!(m601, m709);
        // Index 6 is R from V (column-major, third column, first row).
        assert_eq!(m601[6], 1.402);
        assert_eq!(m709[6], 1.5748);
        // Unit luma column and no R from U in both.
        assert_eq!(m709[..4], [1.0, 1.0, 1.0, 0.0]);
    }

    #[test]
    fn letterbox_mantem_a_proporcao() {
        assert_eq!(
            letterbox_viewport(1000, 1000, 1920, 1080),
            (0, 219, 1000, 562)
        );
        assert_eq!(
            letterbox_viewport(2000, 1000, 1000, 1000),
            (500, 0, 1000, 1000)
        );
        assert_eq!(letterbox_viewport(0, 0, 1920, 1080), (0, 0, 1, 1));
    }

    #[test]
    fn recorte_uv() {
        assert_eq!(uv_crop((1920, 1080), (0, 0), (1920, 1080)), FULL_PICTURE);
        // 1080p decoded into 1088 lines: only the bottom is padded.
        assert_eq!(
            uv_crop((1920, 1088), (0, 0), (1920, 1080)),
            [1.0, 1079.0 / 1088.0, 0.0, 0.0]
        );
        // Padding on all four sides.
        assert_eq!(
            uv_crop((100, 50), (10, 4), (80, 40)),
            [78.0 / 100.0, 38.0 / 50.0, 11.0 / 100.0, 5.0 / 50.0]
        );
        assert_eq!(uv_crop((0, 0), (0, 0), (10, 10)), FULL_PICTURE);
    }

    #[test]
    fn falhas_seguidas_desistem() {
        let mut failures = 0;
        for _ in 1..MAX_DRAW_FAILURES {
            assert_eq!(render_code(&mut failures, Draw::Failed), RENDER_FAILED);
        }
        assert_eq!(render_code(&mut failures, Draw::Failed), RENDER_BROKEN);
        assert_eq!(render_code(&mut failures, Draw::Drawn), RENDER_DREW);
        assert_eq!(render_code(&mut failures, Draw::ContextLost), RENDER_REINIT);
        assert_eq!(failures, 1);
        assert_eq!(RENDER_IDLE, 0);
    }

    #[test]
    fn contexto_gl_perdido_recria() {
        assert_eq!(gl_outcome(0), Draw::Drawn);
        assert_eq!(gl_outcome(0x0507), Draw::ContextLost);
        assert_eq!(gl_outcome(0x0502), Draw::Failed);
    }

    #[test]
    fn cancelar_tentativas() {
        let mut a = Attempts::new();
        assert_eq!(a.register(1, "um"), None);
        assert_eq!(a.register(3, "tres"), Some("um"));
        // An older connect that arrives late must not abort the newer one.
        assert_eq!(a.register(2, "dois"), Some("dois"));
        assert_eq!(a.cancel(2), None);
        assert_eq!(a.cancel(3), Some("tres"));
        // Cancelled before it registered.
        assert_eq!(a.cancel(5), None);
        assert_eq!(a.register(5, "cinco"), Some("cinco"));
        assert_eq!(a.register(6, "seis"), None);
    }
}
