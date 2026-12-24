//! What the app asks of the operating system: logs, timers, power, the screen and the fatal error box.

use tracing_subscriber::filter::{LevelFilter, Targets};

/// Warnings, except where they print the broadcast path: its last segment is the admission token, and a desktop
/// launch puts stderr in the journal. `RUST_LOG` (`pedido`) replaces all of it, a value that does not parse is ignored.
fn filtro(pedido: Option<String>) -> Targets {
    pedido.filter(|v| !v.is_empty()).and_then(|v| v.parse().ok()).unwrap_or_else(|| {
        Targets::new()
            .with_default(LevelFilter::WARN)
            .with_target("moq_net", LevelFilter::ERROR)
            .with_target("iroh_live_node::node", LevelFilter::ERROR)
            // These print the path at ERROR.
            .with_target("moq_net::lite::publisher", LevelFilter::OFF)
            .with_target("moq_net::ietf::session", LevelFilter::OFF)
            .with_target("moq_mux::source", LevelFilter::OFF)
    })
}

/// First line of `main`: warnings on stderr and, on Windows, full speed in the background.
pub fn preparar() {
    use tracing_subscriber::{fmt, prelude::*};
    let filtro = filtro(std::env::var("RUST_LOG").ok());
    // Fails only if something already set a subscriber, and then there are logs.
    let _ = tracing_subscriber::registry().with(fmt::layer().with_writer(std::io::stderr).with_filter(filtro)).try_init();
    #[cfg(windows)]
    sem_economia();
}

/// Behind a full screen game Windows slows the timers and the processor of a background app, and the stream stutters.
#[cfg(windows)]
fn sem_economia() {
    use core::ffi::c_void;
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessInformation(processo: *mut c_void, classe: i32, info: *const c_void, tamanho: u32) -> i32;
    }
    /// `PROCESS_POWER_THROTTLING_STATE`.
    #[repr(C)]
    struct Economia {
        versao: u32,
        controlar: u32,
        ligar: u32,
    }
    // SAFETY: takes a number and touches no memory of ours.
    unsafe {
        timeBeginPeriod(1);
    }
    // EXECUTION_SPEED (1), then also IGNORE_TIMER_RESOLUTION (4), which only Windows 11 knows: Windows 10 is
    // likely to refuse that whole call, and the first one stands.
    for controlar in [1, 1 | 4] {
        let estado = Economia { versao: 1, controlar, ligar: 0 };
        // SAFETY: `estado` has the layout and size Windows reads for class 4, ProcessPowerThrottling. A failure changes nothing.
        unsafe {
            SetProcessInformation(GetCurrentProcess(), 4, (&raw const estado).cast(), size_of::<Economia>() as u32);
        }
    }
}

/// Whether a signal that comes `desde_o_primeiro` after the first one quits at once. Some environments send SIGTERM
/// and SIGHUP together, which must not skip the goodbye.
#[cfg(unix)]
fn sai_na_hora(desde_o_primeiro: std::time::Duration) -> bool {
    desde_o_primeiro >= std::time::Duration::from_secs(1)
}

/// SIGTERM, SIGINT and SIGHUP close the app as closing its window does, so whoever watches is told. Another one,
/// 1 s or more later, quits at once.
#[cfg(unix)]
pub fn fechar_com_sinal(rt: &tokio::runtime::Handle, fechar: impl Fn() + Send + 'static) {
    use tokio::signal::unix::{SignalKind, signal};
    rt.spawn(async move {
        // `nohup` leaves SIGHUP ignored (bit 0 of `SigIgn`), which the handler below would undo: read it first.
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let ignora_hup = status.lines().find_map(|l| l.strip_prefix("SigIgn:")).is_some_and(|m| u64::from_str_radix(m.trim(), 16).is_ok_and(|m| m & 1 != 0));
        let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt()), signal(SignalKind::hangup()))
        else {
            return;
        };
        let mut primeiro: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
                _ = hup.recv(), if !ignora_hup => {}
            }
            match primeiro {
                None => {
                    primeiro = Some(std::time::Instant::now());
                    fechar();
                }
                Some(t) if sai_na_hora(t.elapsed()) => std::process::exit(1),
                Some(_) => {}
            }
        }
    });
}

/// Opened from the menu there is no terminal to read the error in. A failure here changes nothing.
#[cfg(target_os = "linux")]
async fn notificar(texto: &str) -> zbus::Result<()> {
    let dicas = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
    zbus::Connection::session()
        .await?
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            // Application, replaced id, icon, title, body, actions, hints, the server's own duration.
            &("MKV Live", 0u32, "mkv-live", "MKV Live", texto, Vec::<&str>::new(), dicas, -1i32),
        )
        .await?;
    Ok(())
}

/// For a failure that leaves no window to show it in.
pub fn erro_fatal(rt: &tokio::runtime::Handle, m: &str) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBoxW(janela: *mut core::ffi::c_void, texto: *const u16, titulo: *const u16, tipo: u32) -> i32;
        }
        let largo = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: both strings are NUL-terminated and live through the call; no owner window.
        unsafe {
            // 0x10 is MB_ICONERROR.
            MessageBoxW(std::ptr::null_mut(), largo(m).as_ptr(), largo("MKV Live").as_ptr(), 0x10);
        }
    }
    #[cfg(not(windows))]
    eprintln!("{m}");
    #[cfg(target_os = "linux")]
    rt.block_on(async {
        // Bounded: a notification server that hangs must not keep the app alive.
        let aviso = notificar("Não conseguiu abrir a janela. Confira o driver de vídeo.");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), aviso).await;
    });
    #[cfg(not(target_os = "linux"))]
    let _ = rt;
}

/// Keeps the screen on while it lives. Failures are silent: the stream plays either way.
/// Create and drop it on the UI thread: the Windows state belongs to the calling thread.
pub struct TelaAcesa {
    /// Holds the D-Bus connection: the inhibition ends when it closes.
    #[cfg(target_os = "linux")]
    tarefa: tokio::task::JoinHandle<()>,
}

#[cfg(windows)]
unsafe extern "system" {
    fn SetThreadExecutionState(flags: u32) -> u32;
}
#[cfg(windows)]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(windows)]
const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
#[cfg(windows)]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

impl TelaAcesa {
    pub fn new(rt: &tokio::runtime::Handle) -> Self {
        #[cfg(windows)]
        // SAFETY: takes a bit set and touches no memory of ours.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = rt;
        Self {
            #[cfg(target_os = "linux")]
            tarefa: rt.spawn(async {
                let Ok(bus) = zbus::Connection::session().await else { return };
                let inibido = bus
                    .call_method(
                        Some("org.freedesktop.ScreenSaver"),
                        "/org/freedesktop/ScreenSaver",
                        Some("org.freedesktop.ScreenSaver"),
                        "Inhibit",
                        &("MKV Live", "Transmitindo ou assistindo"),
                    )
                    .await;
                if inibido.is_ok() {
                    std::future::pending::<()>().await;
                }
            }),
        }
    }
}

impl Drop for TelaAcesa {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        self.tarefa.abort();
        #[cfg(windows)]
        // SAFETY: as in `new`.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::filter::LevelFilter as N;

    /// Some environments send SIGTERM and SIGHUP together: only a signal the person sends later skips the goodbye.
    #[cfg(unix)]
    #[test]
    fn so_um_sinal_bem_depois_sai_na_hora() {
        use std::time::Duration;
        for (ms, sai) in [(0, false), (999, false), (1000, true), (5000, true)] {
            assert_eq!(sai_na_hora(Duration::from_millis(ms)), sai, "{ms} ms");
        }
    }

    #[test]
    fn o_codigo_nao_vai_para_o_log() {
        let passa = |f: &Targets, alvo: &str, nivel: N| f.would_enable(alvo, &nivel.into_level().unwrap());
        for pedido in [None, Some(String::new()), Some("a=b=c".to_string())] {
            let f = filtro(pedido);
            assert!(passa(&f, "mkv_live", N::WARN) && !passa(&f, "mkv_live", N::INFO));
            assert!(passa(&f, "moq_net::model", N::ERROR) && !passa(&f, "moq_net::lite::subscriber", N::WARN));
            assert!(!passa(&f, "iroh_live_node::node", N::WARN));
            for alvo in ["moq_net::lite::publisher", "moq_net::ietf::session", "moq_mux::source"] {
                assert!(!passa(&f, alvo, N::ERROR), "{alvo}");
            }
        }
        assert!(passa(&filtro(Some("debug".into())), "moq_net::lite::subscriber", N::DEBUG));
    }
}
