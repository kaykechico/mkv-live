//! The PC app's automatic update: what runs when and what the screen then says. `atualiza` does the work.
//!
//! Only in official builds (see [`OFICIAL`]). Once per run and only while idle: look for a newer release, download it beside the program and swap it in.
//! A broadcast or a watched stream that starts in the middle cancels the download, which starts over when idle.

use std::{
    error::Error as _,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use atualiza::{Erro, Novidade};
use tokio::{runtime::Handle, task::JoinHandle};

/// Where a person gets the new version when the program cannot put it in place itself.
pub const PAGINA: &str = "https://github.com/kaykechico/mkv-live/releases";

/// This system's program in a release; `None` where there is none to download.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ARQUIVO: Option<&str> = Some("mkv-live-linux-x86_64");
#[cfg(all(windows, target_arch = "x86_64"))]
const ARQUIVO: Option<&str> = Some("mkv-live-windows-x86_64.exe");
#[cfg(not(all(any(target_os = "linux", windows), target_arch = "x86_64")))]
const ARQUIVO: Option<&str> = None;

#[derive(PartialEq, Debug, Clone, Copy)]
enum Situacao {
    NaoProcurou,
    Achou,
    Baixando,
    Outra,
}

#[derive(PartialEq, Debug)]
enum Passo {
    Procurar,
    Baixar,
    Cancelar,
    Esperar,
}

/// The internet belongs to the video: nothing starts while busy and a download in flight is dropped.
fn passo(situacao: Situacao, ocupado: bool) -> Passo {
    match (situacao, ocupado) {
        (Situacao::NaoProcurou, false) => Passo::Procurar,
        (Situacao::Achou, false) => Passo::Baixar,
        (Situacao::Baixando, true) => Passo::Cancelar,
        _ => Passo::Esperar,
    }
}

#[derive(PartialEq, Debug, Clone)]
pub enum Aviso {
    /// Already in place: the next start runs it.
    Instalada(String),
    /// The program's folder cannot be written to.
    Disponivel(String),
}

impl Aviso {
    /// What the line says and what its button reads.
    pub fn textos(&self) -> (String, &'static str) {
        match self {
            Self::Instalada(v) => (format!("Versão {v} instalada. Vale na próxima vez que abrir."), "Reiniciar agora"),
            Self::Disponivel(v) => (format!("Versão {v} disponível."), "Abrir downloads"),
        }
    }
}

/// The notice on screen: only while idle (restarting would cut a stream) and after any error alert.
pub fn visivel(aviso: Option<&Aviso>, ocupado: bool, alerta: bool) -> Option<&Aviso> {
    aviso.filter(|_| !ocupado && !alerta)
}

enum Fase {
    /// Nothing (more) to do in this run.
    Parada,
    NaoProcurou,
    Procurando(JoinHandle<atualiza::Result<Option<Novidade>>>),
    Achou(Novidade),
    Baixando(Novidade, JoinHandle<atualiza::Result<()>>),
    Trocando(String, JoinHandle<atualiza::Result<()>>),
}

pub struct Atualizacao {
    /// The running program's file, read when it started.
    caminho: PathBuf,
    fase: Fase,
    pub aviso: Option<Aviso>,
}

impl Atualizacao {
    /// `caminho`: the program to update. Unofficial and development builds and tests never look.
    pub fn nova(caminho: Option<PathBuf>) -> Self {
        let ligada = liga(OFICIAL, cfg!(debug_assertions), cfg!(test)) && ARQUIVO.is_some();
        match caminho.filter(|_| ligada) {
            Some(caminho) => Self { caminho, fase: Fase::NaoProcurou, aviso: None },
            None => Self { caminho: PathBuf::new(), fase: Fase::Parada, aviso: None },
        }
    }

    /// Takes in what finished and takes the next step. Never blocks: all the work is on the runtime.
    pub fn poll(&mut self, ocupado: bool, rt: &Handle) {
        self.fase = match std::mem::replace(&mut self.fase, Fase::Parada) {
            Fase::Procurando(h) if h.is_finished() => match colher(rt, h) {
                Ok(Some(novidade)) => Fase::Achou(novidade),
                Ok(None) => Fase::Parada,
                Err(e) => {
                    registrar(&e);
                    Fase::Parada
                }
            },
            Fase::Baixando(novidade, h) if h.is_finished() => match colher(rt, h) {
                Ok(()) => {
                    let (novo, atual) = (ao_lado(&self.caminho), self.caminho.clone());
                    // Local renames only: not cancelled by a stream that starts now.
                    let troca = rt.spawn_blocking(move || atualiza::trocar(&novo, &atual));
                    Fase::Trocando(novidade.versao().to_owned(), troca)
                }
                Err(e) => {
                    self.falhou(&e, novidade.versao());
                    Fase::Parada
                }
            },
            Fase::Trocando(versao, h) if h.is_finished() => {
                match colher(rt, h) {
                    Ok(()) => self.aviso = Some(Aviso::Instalada(versao)),
                    Err(e) => self.falhou(&e, &versao),
                }
                Fase::Parada
            }
            fase => fase,
        };
        let situacao = match self.fase {
            Fase::NaoProcurou => Situacao::NaoProcurou,
            Fase::Achou(_) => Situacao::Achou,
            Fase::Baixando(..) => Situacao::Baixando,
            _ => Situacao::Outra,
        };
        let passo = passo(situacao, ocupado);
        self.fase = match (passo, std::mem::replace(&mut self.fase, Fase::Parada)) {
            (Passo::Procurar, _) => {
                let (caminho, arquivo) = (self.caminho.clone(), ARQUIVO.unwrap_or_default());
                Fase::Procurando(rt.spawn(async move {
                    atualiza::limpar_antigo(&caminho);
                    apagar_sobra(&ao_lado(&caminho));
                    atualiza::procurar(env!("CARGO_PKG_VERSION"), arquivo).await
                }))
            }
            (Passo::Baixar, Fase::Achou(novidade)) => {
                let (copia, destino) = (novidade.clone(), ao_lado(&self.caminho));
                Fase::Baixando(novidade, rt.spawn(async move { atualiza::baixar(&copia, &destino).await }))
            }
            (Passo::Cancelar, Fase::Baixando(novidade, h)) => {
                // Dropping the download removes its partial file.
                h.abort();
                Fase::Achou(novidade)
            }
            (_, fase) => fase,
        };
    }

    fn falhou(&mut self, erro: &Erro, versao: &str) {
        if matches!(erro, Erro::SemPermissao) {
            self.aviso = Some(Aviso::Disponivel(versao.to_owned()));
        }
        registrar(erro);
    }

    /// The program is being put in place: the process must not end now.
    pub fn trocando(&self) -> bool {
        matches!(self.fase, Fase::Trocando(..))
    }

    /// Something is in flight and the app has to keep polling.
    pub fn trabalhando(&self) -> bool {
        matches!(self.fase, Fase::Procurando(_) | Fase::Baixando(..) | Fase::Trocando(..))
    }

    /// On exit: a search or download is dropped; a swap in flight is returned, to be waited for.
    pub fn ao_sair(&mut self) -> Option<JoinHandle<atualiza::Result<()>>> {
        match std::mem::replace(&mut self.fase, Fase::Parada) {
            Fase::Trocando(_, h) => return Some(h),
            Fase::Procurando(h) => h.abort(),
            Fase::Baixando(_, h) => h.abort(),
            _ => {}
        }
        None
    }
}

/// The result of a task that already finished.
fn colher<T>(rt: &Handle, h: JoinHandle<atualiza::Result<T>>) -> atualiza::Result<T> {
    rt.block_on(h).unwrap_or_else(|e| Err(Erro::Arquivo(io::Error::other(e))))
}

/// Silent on screen. The causes name the release's public address at most, nothing about who runs it.
fn registrar(erro: &Erro) {
    let causa = erro.source().map(ToString::to_string).unwrap_or_default();
    tracing::warn!("Atualização: {erro} {causa}");
}

/// Set when compiling what gets published (`MKV_LIVE_OFICIAL=1`): a program built by whoever uses it is never
/// replaced.
pub const OFICIAL: bool = match option_env!("MKV_LIVE_OFICIAL") {
    // As bytes: a `str` cannot be matched in a constant.
    Some(valor) => matches!(valor.as_bytes(), b"1"),
    None => false,
};

fn liga(oficial: bool, depuracao: bool, teste: bool) -> bool {
    oficial && !depuracao && !teste
}

/// A download that never got to be swapped in. A recent one may be another copy's, about to be.
fn apagar_sobra(novo: &Path) {
    let parada = std::fs::metadata(novo).and_then(|m| m.modified()).ok().and_then(|quando| quando.elapsed().ok());
    if parada.is_some_and(|tempo| tempo > Duration::from_secs(60 * 60)) {
        let _ = std::fs::remove_file(novo);
    }
}

#[cfg(test)]
impl Atualizacao {
    pub fn em_troca(troca: JoinHandle<atualiza::Result<()>>) -> Self {
        Self { caminho: PathBuf::new(), fase: Fase::Trocando("9.9.9".into(), troca), aviso: None }
    }
}

/// Where the new program is downloaded to, in the same folder so the swap is a rename.
fn ao_lado(programa: &Path) -> PathBuf {
    let mut nome = programa.as_os_str().to_owned();
    nome.push(".novo");
    nome.into()
}

/// Starts the program again, with no argument at all.
pub fn reabrir(programa: &Path) -> io::Result<()> {
    let abrir = || std::process::Command::new(programa).spawn().map(drop);
    // An antivirus may still be holding the new file: once more after a moment.
    abrir().or_else(|_| {
        std::thread::sleep(Duration::from_secs(1));
        abrir()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::runtime::Runtime;

    #[test]
    fn so_trabalha_com_o_app_ocioso() {
        use Passo::*;
        for (situacao, ocioso, ocupado) in [
            (Situacao::NaoProcurou, Procurar, Esperar),
            (Situacao::Achou, Baixar, Esperar),
            // A broadcast that starts in the middle of a download takes the internet back.
            (Situacao::Baixando, Esperar, Cancelar),
            (Situacao::Outra, Esperar, Esperar),
        ] {
            assert_eq!((passo(situacao, false), passo(situacao, true)), (ocioso, ocupado), "{situacao:?}");
        }
    }

    #[test]
    fn aviso_so_ocioso_e_depois_dos_erros() {
        let a = Aviso::Instalada("9.9.9".into());
        assert_eq!(visivel(Some(&a), false, false), Some(&a));
        assert_eq!(visivel(Some(&a), true, false), None, "ocupado");
        assert_eq!(visivel(Some(&a), false, true), None, "o alerta de erro vem antes");
        assert_eq!(visivel(None, false, false), None);
    }

    #[test]
    fn so_o_build_oficial_se_atualiza() {
        for (oficial, depuracao, teste, esperado) in [(true, false, false, true), (false, false, false, false), (true, true, false, false), (true, false, true, false)] {
            assert_eq!(liga(oficial, depuracao, teste), esperado, "{oficial} {depuracao} {teste}");
        }
    }

    #[test]
    fn sobra_de_download_sai_so_depois_de_uma_hora() {
        use std::{fs, time::SystemTime};
        let pasta = std::env::temp_dir().join(format!("mkv-live-sobra-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        let (velha, recente) = (pasta.join("velha.novo"), pasta.join("recente.novo"));
        fs::write(&velha, "x").unwrap();
        fs::write(&recente, "x").unwrap();
        let ha_duas_horas = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        fs::File::options().write(true).open(&velha).unwrap().set_modified(ha_duas_horas).unwrap();
        for sobra in [&velha, &recente, &pasta.join("nao-existe")] {
            apagar_sobra(sobra);
        }
        let ficou = (velha.exists(), recente.exists());
        fs::remove_dir_all(&pasta).unwrap();
        assert_eq!(ficou, (false, true));
    }

    /// The `Cancelar` step in `poll`, and the start over once idle again.
    #[test]
    fn transmissao_cancela_o_download_e_o_ocioso_retoma() {
        let rt = Runtime::new().unwrap();
        let (solta, soltou) = std::sync::mpsc::channel::<()>();
        let baixando = rt.spawn(async move {
            let _solta = solta;
            std::future::pending().await
        });
        let pasta = std::env::temp_dir().join(format!("mkv-live-cancela-{}", std::process::id()));
        std::fs::create_dir_all(&pasta).unwrap();
        let mut a = em(Fase::Baixando(Novidade::de_mentira(), baixando));
        a.caminho = pasta.join("mkv-live");
        a.poll(true, rt.handle());
        assert!(matches!(a.fase, Fase::Achou(_)));
        // The task itself is gone, with whatever it held.
        assert_eq!(soltou.recv_timeout(Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        a.poll(false, rt.handle());
        assert!(matches!(a.fase, Fase::Baixando(..)));
        // Nothing listens there: it ends in silence.
        ate_parar(&mut a, &rt);
        assert_eq!(a.aviso, None);
        std::fs::remove_dir_all(&pasta).unwrap();
    }

    /// An antivirus may hold the new file for a moment: a second try.
    #[cfg(target_os = "linux")]
    #[test]
    fn reabrir_tenta_de_novo() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let pasta = std::env::temp_dir().join(format!("mkv-live-segunda-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        let programa = pasta.join("mkv-live");
        assert!(reabrir(&programa).is_err(), "nunca apareceu");
        let (depois, pronto) = (programa.clone(), pasta.join("pronto"));
        let criar = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            fs::write(&pronto, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&pronto, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(pronto, depois).unwrap();
        });
        let reabriu = reabrir(&programa);
        criar.join().unwrap();
        fs::remove_dir_all(&pasta).unwrap();
        reabriu.unwrap();
    }

    #[test]
    fn teste_nao_procura_atualizacao() {
        let rt = Runtime::new().unwrap();
        let mut a = Atualizacao::nova(Some(std::env::current_exe().unwrap()));
        a.poll(false, rt.handle());
        assert!(matches!(a.fase, Fase::Parada) && !a.trabalhando());
    }

    fn ate_parar(a: &mut Atualizacao, rt: &Runtime) {
        for _ in 0..500 {
            a.poll(false, rt.handle());
            if !a.trabalhando() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(a.fase, Fase::Parada), "uma vez por abertura");
    }

    fn em(fase: Fase) -> Atualizacao {
        Atualizacao { caminho: PathBuf::new(), fase, aviso: None }
    }

    #[test]
    fn o_que_cada_fim_diz() {
        let rt = Runtime::new().unwrap();
        for (erro, aviso) in [
            (None, Some(Aviso::Instalada("9.9.9".into()))),
            (Some(Erro::SemPermissao), Some(Aviso::Disponivel("9.9.9".into()))),
            (Some(Erro::Assinatura), None),
            (Some(Erro::EmUso), None),
        ] {
            let mut a = em(Fase::Trocando("9.9.9".into(), rt.spawn(async move { erro.map_or(Ok(()), Err) })));
            ate_parar(&mut a, &rt);
            assert_eq!(a.aviso, aviso);
        }
        // A search that fails is silent and not repeated.
        let mut a = em(Fase::Procurando(rt.spawn(async { Err(Erro::Assinatura) })));
        ate_parar(&mut a, &rt);
        assert_eq!(a.aviso, None);
    }

    #[test]
    fn sair_espera_a_troca_e_larga_o_resto() {
        let rt = Runtime::new().unwrap();
        let mut a = em(Fase::Trocando("9.9.9".into(), rt.spawn(async { Ok(()) })));
        assert!(a.ao_sair().is_some());
        let mut a = em(Fase::Procurando(rt.spawn(std::future::pending())));
        assert!(a.ao_sair().is_none());
        assert!(matches!(a.fase, Fase::Parada));
    }

    /// A pretend program swaps itself and what is reopened is the new one.
    #[cfg(target_os = "linux")]
    #[test]
    fn reabrir_pega_o_programa_novo() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let rt = Runtime::new().unwrap();
        let pasta = std::env::temp_dir().join(format!("mkv-live-reabrir-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        let (programa, saida) = (pasta.join("mkv-live"), pasta.join("saida"));
        let roteiro = |quem: &str| format!("#!/bin/sh\necho {quem} $# > '{}'\n", saida.display());
        fs::write(&programa, roteiro("velho")).unwrap();
        fs::set_permissions(&programa, fs::Permissions::from_mode(0o755)).unwrap();
        // What `baixar` leaves: the new program, private, beside the old one.
        let novo = ao_lado(&programa);
        fs::write(&novo, roteiro("novo")).unwrap();
        fs::set_permissions(&novo, fs::Permissions::from_mode(0o600)).unwrap();
        let (de, para) = (novo.clone(), programa.clone());
        let mut a = em(Fase::Trocando("9.9.9".into(), rt.spawn_blocking(move || atualiza::trocar(&de, &para))));
        ate_parar(&mut a, &rt);
        reabrir(&programa).unwrap();
        let mut dito = String::new();
        for _ in 0..500 {
            dito = fs::read_to_string(&saida).unwrap_or_default();
            if !dito.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // No argument of any kind.
        assert_eq!(dito, "novo 0\n");
        assert!(!novo.exists());
        fs::remove_dir_all(&pasta).unwrap();
    }
}
