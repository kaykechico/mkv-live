//! Updates MKV Live: finds a newer signed release, downloads the program and puts it in place.
//! No UI. Any error means "stay on the current version"; the apps decide whether to say anything.
//!
//! Trust: `atualizacao.json.sig` is checked against the built-in key before the JSON is read, and the
//! program must have the size and SHA-256 written there. Made by `scripts/assinar.sh`.
//!
//! In the program's folder: [`limpar_antigo`] at startup, then [`procurar`], [`baixar`] and [`trocar`].

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::io::AsyncWriteExt;

/// Public half of the release key. `scripts/assinar.sh` reads this line.
const CHAVE: &str = "bda7097f911da982137becce5612ad6534d82286ae3135cc22c3db8cc7d018ae";
/// Branch that holds only the signed notice of the latest version, so the release page lists just the programs.
const AVISO: &str = "https://raw.githubusercontent.com/kaykechico/mkv-live/atualizacao";
const LANCAMENTOS: &str = "https://github.com/kaykechico/mkv-live/releases";
const MAX_JSON: usize = 64 * 1024;
const MAX_PROGRAMA: u64 = 200 * 1024 * 1024;
const PRAZO_AVISO: Duration = Duration::from_secs(30);
/// 200 MB at about 1 Mbit/s.
const PRAZO_PROGRAMA: Duration = Duration::from_secs(30 * 60);
/// A partial download untouched for this long is nobody's: longer than [`PRAZO_PROGRAMA`].
const PARTE_ABANDONADA: Duration = Duration::from_secs(60 * 60);

/// The version mark `scripts/assinar.sh` looks for inside the Linux program, so an old build is not signed
/// as a new version. Call it once from the app's crate, so the linker keeps the text:
/// `std::hint::black_box(atualiza::marca!());`
#[macro_export]
macro_rules! marca {
    () => {
        concat!("mkv-live/", env!("CARGO_PKG_VERSION"), ";")
    };
}

#[derive(Debug)]
pub enum Erro {
    /// No connection, no release, time out, redirect refused.
    Rede(reqwest::Error),
    Arquivo(io::Error),
    /// The program's folder cannot be written to: the user has to update by hand.
    SemPermissao,
    /// Windows: some other process (an antivirus, mostly) holds one of the files.
    EmUso,
    Assinatura,
    /// Signed or downloaded content that is not what it should be.
    Invalido(&'static str),
}

pub type Result<T> = std::result::Result<T, Erro>;

impl fmt::Display for Erro {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rede(_) => f.write_str("Não deu para baixar a atualização."),
            Self::Arquivo(_) => f.write_str("Não deu para gravar a atualização."),
            Self::SemPermissao => f.write_str("Sem permissão para atualizar na pasta do programa."),
            Self::EmUso => f.write_str("O arquivo do programa está em uso. Tente atualizar de novo mais tarde."),
            Self::Assinatura => f.write_str("A atualização não passou na conferência."),
            Self::Invalido(motivo) => write!(f, "Atualização ignorada: {motivo}."),
        }
    }
}

impl std::error::Error for Erro {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rede(e) => Some(e),
            Self::Arquivo(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for Erro {
    fn from(e: reqwest::Error) -> Self {
        Self::Rede(e)
    }
}

impl From<io::Error> for Erro {
    fn from(e: io::Error) -> Self {
        // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION; on Unix these numbers mean other things.
        if cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33)) {
            return Self::EmUso;
        }
        match e.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => Self::SemPermissao,
            _ => Self::Arquivo(e),
        }
    }
}

/// A newer release. Only made from a manifest whose signature was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Novidade {
    versao: String,
    url: String,
    tamanho: u64,
    sha256: [u8; 32],
}

impl Novidade {
    pub fn versao(&self) -> &str {
        &self.versao
    }

    /// Size of the program in bytes.
    pub fn tamanho(&self) -> u64 {
        self.tamanho
    }

    /// For the apps' own tests: a release that was never signed. Nothing listens where it would come from.
    #[cfg(feature = "teste")]
    pub fn de_mentira() -> Self {
        Self { versao: "9.9.9".into(), url: "https://127.0.0.1:9/nada".into(), tamanho: 1, sha256: [0; 32] }
    }
}

/// Checks a downloaded manifest and its signature. `Ok(None)`: already up to date.
/// `nome_arquivo` is the app's own release file name, never taken from the manifest.
pub fn verificar(json: &[u8], sig: &[u8], versao_atual: &str, nome_arquivo: &str) -> Result<Option<Novidade>> {
    verificar_com(&chave()?, LANCAMENTOS, json, sig, versao_atual, nome_arquivo)
}

fn chave() -> Result<[u8; 32]> {
    de_hex(CHAVE).ok_or(Erro::Assinatura)
}

fn verificar_com(
    chave: &[u8; 32],
    base: &str,
    json: &[u8],
    sig: &[u8],
    versao_atual: &str,
    nome_arquivo: &str,
) -> Result<Option<Novidade>> {
    let sig = Signature::from_slice(sig).map_err(|_| Erro::Assinatura)?;
    VerifyingKey::from_bytes(chave)
        .and_then(|chave| chave.verify_strict(json, &sig))
        .map_err(|_| Erro::Assinatura)?;

    let json: serde_json::Value = serde_json::from_slice(json).map_err(|_| Erro::Invalido("manifesto ilegível"))?;
    if json["app"] != "mkv-live" {
        return Err(Erro::Invalido("manifesto de outro programa"));
    }
    let versao = json["versao"].as_str().ok_or(Erro::Invalido("manifesto sem versão"))?;
    let nova = numeros(versao).ok_or(Erro::Invalido("versão malformada"))?;
    let atual = numeros(versao_atual).ok_or(Erro::Invalido("versão atual malformada"))?;
    // Never back: an old signed manifest served again must not downgrade.
    if nova <= atual {
        return Ok(None);
    }
    let arquivo = &json["arquivos"][nome_arquivo];
    let tamanho = arquivo["tamanho"]
        .as_u64()
        .filter(|t| (1..=MAX_PROGRAMA).contains(t))
        .ok_or(Erro::Invalido("sem arquivo para este sistema ou tamanho fora do limite"))?;
    let sha256 = arquivo["sha256"].as_str().and_then(de_hex).ok_or(Erro::Invalido("sha256 malformado"))?;
    Ok(Some(Novidade {
        versao: versao.to_owned(),
        url: format!("{base}/download/v{versao}/{nome_arquivo}"),
        tamanho,
        sha256,
    }))
}

/// `x.y.z`, digits only.
fn numeros(versao: &str) -> Option<[u64; 3]> {
    let mut partes = versao
        .split('.')
        .map(|p| p.bytes().all(|b| b.is_ascii_digit()).then(|| p.parse().ok()).flatten());
    let numeros = [partes.next()??, partes.next()??, partes.next()??];
    partes.next().is_none().then_some(numeros)
}

fn de_hex(texto: &str) -> Option<[u8; 32]> {
    if texto.len() != 64 || !texto.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&texto[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(bytes)
}

/// HTTPS only, redirects included. The tests' loopback server is the one exception, in test builds only.
fn seguro(url: &reqwest::Url) -> bool {
    url.scheme() == "https" || (cfg!(test) && url.host_str() == Some("127.0.0.1"))
}

fn cliente() -> Result<reqwest::Client> {
    montar_cliente(cfg!(test))
}

/// `de_teste` is only ever true in test builds: plain HTTP to the loopback server.
fn montar_cliente(de_teste: bool) -> Result<reqwest::Client> {
    // Given whole to reqwest, so nothing depends on a process-wide rustls provider being installed.
    // Deprecated for lacking post-quantum key exchange, which a public, signed download does not need.
    #[allow(deprecated)]
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring has TLS 1.2 and 1.3")
        .with_root_certificates(rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() })
        .with_no_client_auth();
    let redirecionar = reqwest::redirect::Policy::custom(|tentativa| {
        if tentativa.previous().len() > 5 {
            tentativa.error("redirecionamentos demais")
        } else if !seguro(tentativa.url()) {
            tentativa.error("redirecionamento sem HTTPS")
        } else {
            tentativa.follow()
        }
    });
    let cliente = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .redirect(redirecionar)
        .https_only(!de_teste)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(PRAZO_AVISO);
    // A proxy set in the environment must not catch the tests' loopback server.
    let cliente = if de_teste { cliente.no_proxy() } else { cliente };
    Ok(cliente.build()?)
}

/// A small answer, refused as soon as it passes `teto` bytes.
async fn obter(cliente: &reqwest::Client, url: String, teto: usize) -> Result<Vec<u8>> {
    let mut resposta = cliente.get(url).timeout(PRAZO_AVISO).send().await?.error_for_status()?;
    let mut corpo = Vec::new();
    while let Some(parte) = resposta.chunk().await? {
        if corpo.len() + parte.len() > teto {
            return Err(Erro::Invalido("resposta grande demais"));
        }
        corpo.extend_from_slice(&parte);
    }
    Ok(corpo)
}

/// Asks GitHub for the latest release. `Ok(None)`: already up to date.
pub async fn procurar(versao_atual: &str, nome_arquivo: &str) -> Result<Option<Novidade>> {
    procurar_em(AVISO, LANCAMENTOS, &chave()?, versao_atual, nome_arquivo).await
}

async fn procurar_em(
    aviso: &str,
    base: &str,
    chave: &[u8; 32],
    versao_atual: &str,
    nome_arquivo: &str,
) -> Result<Option<Novidade>> {
    let cliente = cliente()?;
    let json = obter(&cliente, format!("{aviso}/atualizacao.json"), MAX_JSON).await?;
    let sig = obter(&cliente, format!("{aviso}/atualizacao.json.sig"), Signature::BYTE_SIZE).await?;
    verificar_com(chave, base, &json, &sig, versao_atual, nome_arquivo)
}

struct Apagar(PathBuf);

impl Drop for Apagar {
    fn drop(&mut self) {
        // Already renamed away when all went well.
        let _ = fs::remove_file(&self.0);
    }
}

fn com_sufixo(caminho: &Path, sufixo: &str) -> PathBuf {
    let mut texto = OsString::from(caminho);
    texto.push(sufixo);
    texto.into()
}

/// Unique among processes and among calls.
fn unico() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let agora = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("{}-{agora}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// The files next to `caminho` named after it plus `sufixo` and anything else.
fn irmaos(caminho: &Path, sufixo: &str) -> Vec<PathBuf> {
    let (Some(pasta), Some(nome)) = (caminho.parent(), caminho.file_name()) else {
        return Vec::new();
    };
    let pasta = if pasta.as_os_str().is_empty() { Path::new(".") } else { pasta };
    let mut prefixo = nome.to_owned();
    prefixo.push(sufixo);
    fs::read_dir(pasta)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|item| item.file_name().as_encoded_bytes().starts_with(prefixo.as_encoded_bytes()))
        .map(|item| item.path())
        .collect()
}

/// Removes what killed downloads left next to `destino`. A recent one may be another copy's, still going.
fn limpar_partes(destino: &Path) {
    for parte in irmaos(destino, ".parte-") {
        let parada = fs::metadata(&parte).and_then(|m| m.modified()).ok().and_then(|quando| quando.elapsed().ok());
        if parada.is_some_and(|tempo| tempo > PARTE_ABANDONADA) {
            let _ = fs::remove_file(parte);
        }
    }
}

/// Windows: an antivirus opens a program just written and for a moment it cannot be renamed. Insists for 2 s.
fn insistir(mut operacao: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..20 {
        match operacao() {
            Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(100)),
            resultado => return resultado,
        }
    }
    operacao()
}

fn renomear(de: &Path, para: &Path) -> io::Result<()> {
    if cfg!(windows) { insistir(|| fs::rename(de, para)) } else { fs::rename(de, para) }
}

/// Downloads the program to `destino`, which should be in the program's folder (see [`trocar`]).
///
/// The data goes to a `.parte-*` file, private to the user on Unix, which is renamed to `destino` only when
/// size and SHA-256 are right and it is on disk. On error the `.parte` is removed and whatever was at
/// `destino` stays; if the process dies, a later call removes the `.parte` once it is an hour old.
/// [`trocar`] gives it the program's mode.
pub async fn baixar(novidade: &Novidade, destino: &Path) -> Result<()> {
    limpar_partes(destino);
    // A name of its own, so two downloads at once can never put each other's half file at `destino`.
    let parte = com_sufixo(destino, &format!(".parte-{}", unico()));
    let mut opcoes = tokio::fs::OpenOptions::new();
    opcoes.write(true).create_new(true);
    #[cfg(unix)]
    opcoes.mode(0o600);
    let mut arquivo = opcoes.open(&parte).await?;
    let parte = Apagar(parte);

    let cliente = cliente()?;
    let mut resposta = cliente.get(&novidade.url).timeout(PRAZO_PROGRAMA).send().await?.error_for_status()?;
    let tamanho_errado = Erro::Invalido("tamanho diferente do anunciado");
    if resposta.content_length().is_some_and(|n| n != novidade.tamanho) {
        return Err(tamanho_errado);
    }
    let mut recebido = 0;
    let mut sha256 = Sha256::new();
    while let Some(pedaco) = resposta.chunk().await? {
        recebido += pedaco.len() as u64;
        if recebido > novidade.tamanho {
            return Err(tamanho_errado);
        }
        sha256.update(&pedaco);
        arquivo.write_all(&pedaco).await?;
    }
    if recebido != novidade.tamanho {
        return Err(tamanho_errado);
    }
    if sha256.finalize().as_slice() != novidade.sha256 {
        return Err(Erro::Invalido("conteúdo diferente do anunciado"));
    }
    arquivo.flush().await?;
    arquivo.sync_all().await?;
    drop(arquivo);
    let destino = destino.to_owned();
    // May wait (Windows): off the async threads.
    tokio::task::spawn_blocking(move || renomear(&parte.0, &destino)).await.map_err(io::Error::other)??;
    Ok(())
}

/// Puts `novo` where the program `atual` is, with its mode (the owner can always run it). Both must be in
/// the same folder. On error the old program is still at `atual` and `novo` is removed.
/// On Windows it may block for a few seconds.
pub fn trocar(novo: &Path, atual: &Path) -> Result<()> {
    let resultado = if cfg!(windows) {
        trocar_afastando(novo, atual)
    } else {
        // Atomic, and the running program keeps its file.
        copiar_modo(atual, novo).and_then(|()| fs::rename(novo, atual)).map_err(Erro::from)
    };
    if resultado.is_err() {
        let _ = fs::remove_file(novo);
    }
    resultado
}

fn copiar_modo(atual: &Path, novo: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let modo = fs::metadata(atual)?.permissions().mode() & 0o777 | 0o100;
        fs::set_permissions(novo, fs::Permissions::from_mode(modo))?;
    }
    #[cfg(not(unix))]
    let _ = (atual, novo);
    Ok(())
}

/// Windows: a running .exe cannot be replaced, but it can be renamed out of the way.
fn trocar_afastando(novo: &Path, atual: &Path) -> Result<()> {
    trocar_afastando_com(novo, atual, renomear)
}

fn trocar_afastando_com(novo: &Path, atual: &Path, renomear: impl Fn(&Path, &Path) -> io::Result<()>) -> Result<()> {
    // A new name each time: an older one may be held by a copy still running from it.
    let antigo = com_sufixo(atual, &format!(".antigo-{}", unico()));
    renomear(atual, &antigo)?;
    // shortcut: a power cut between these two renames leaves no file at `atual`, only the `.antigo-*`, to be
    // renamed back by hand (say so in the README); MoveFileTransacted or a launcher if it ever happens.
    if let Err(e) = renomear(novo, atual) {
        // If even this fails, the program is still there as `.antigo-*`.
        renomear(&antigo, atual)?;
        return Err(e.into());
    }
    Ok(())
}

/// Call at startup: removes the programs left aside by [`trocar`]. Only Windows leaves them.
pub fn limpar_antigo(atual: &Path) {
    if cfg!(windows) {
        apagar_antigos(atual);
    }
}

/// Only the names `trocar` makes: a backup made by hand is never touched.
fn apagar_antigos(atual: &Path) {
    // With nothing at `atual`, one of them may be the only copy.
    if !atual.exists() {
        return;
    }
    let Some(nome) = atual.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefixo = format!("{nome}.antigo-");
    for antigo in irmaos(atual, ".antigo-") {
        let resto = antigo.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(&prefixo));
        if resto.is_some_and(de_unico) {
            // Fails while a copy still runs from it: a later start gets it.
            let _ = fs::remove_file(antigo);
        }
    }
}

/// The shape `unico` gives: pid, nanoseconds since 1970 and a counter. No date written by hand has 19 digits.
fn de_unico(texto: &str) -> bool {
    let partes: Vec<&str> = texto.split('-').collect();
    partes.len() == 3
        && partes.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && partes[1].len() >= 19
}

/// The file of the running program, also after [`trocar`] replaced it, with symlinks resolved.
pub fn caminho_do_programa() -> Result<PathBuf> {
    Ok(resolver(std::env::current_exe()?, Path::new("/proc/self/exe"))?)
}

/// `proprio`: a path that always opens the running file (Linux).
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn resolver(caminho: PathBuf, proprio: &Path) -> io::Result<PathBuf> {
    // Linux adds " (deleted)" once the file the program started from is gone. The name is only taken as it
    // is when it is that very file: anyone may create one called like that in a shared folder.
    #[cfg(target_os = "linux")]
    let caminho = {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let arquivo = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        match caminho.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(sem) if arquivo(&caminho).is_none() || arquivo(&caminho) != arquivo(proprio) => {
                PathBuf::from(std::ffi::OsStr::from_bytes(sem))
            }
            _ => caminho,
        }
    };
    if caminho.is_symlink() { caminho.canonicalize() } else { Ok(caminho) }
}

#[cfg(test)]
mod testes;
