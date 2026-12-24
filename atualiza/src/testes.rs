use super::*;
use ed25519_dalek::{Signer, SigningKey};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant, SystemTime},
};

// Made by scripts/assinar.sh (openssl) with a throwaway key; only its public half was kept.
const PUB_OPENSSL: &str = "ae1950bbf1af6c3f2234d9dbfe501fdf9369a5a40e9f619dbcc041dc87c86b6b";
const JSON_OPENSSL: &str = concat!(
    r#"{"app":"mkv-live","versao":"9.9.9","arquivos":{"mkv-live-linux-x86_64":{"sha256":"def4d29928669ff2c7edaa34355b7348bfa2fc53a10be8d17ac03af55bf407cc","tamanho":22},"#,
    r#""mkv-live-windows-x86_64.exe":{"sha256":"5a14c4ee7c5d49e4c3e03ef71417fbb578a116a102d707f1f46f29b8715e9b7b","tamanho":28},"#,
    r#""mkv-live-android-arm64.apk":{"sha256":"3c889fa177c081022bccafcf11965d90554bc488310cc1f6098d3b0002e84258","tamanho":27}}}"#,
    "\n"
);
const SIG_OPENSSL: [&str; 2] = [
    "e1a0e14ce036af40cbadfc0b51d7bdd8f10f4b4091e1f7b9e6c905f1b77d3732",
    "058ac04146302b7b0815055ebdf16aef957600c261aaaeea7e7967d67e16db0f",
];

const NOME: &str = "mkv-live-linux-x86_64";
const PROGRAMA: &[u8] = b"programa novo";

fn chave() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn publica() -> [u8; 32] {
    chave().verifying_key().to_bytes()
}

fn assinar(json: &str) -> Vec<u8> {
    chave().sign(json.as_bytes()).to_bytes().to_vec()
}

fn soma(dados: &[u8]) -> String {
    Sha256::digest(dados).iter().map(|b| format!("{b:02x}")).collect()
}

fn manifesto(app: &str, versao: &str, sha256: &str, tamanho: &str) -> String {
    format!(r#"{{"app":"{app}","versao":"{versao}","arquivos":{{"{NOME}":{{"sha256":"{sha256}","tamanho":{tamanho}}}}}}}"#)
}

fn bom(versao: &str) -> String {
    manifesto("mkv-live", versao, &soma(PROGRAMA), &PROGRAMA.len().to_string())
}

fn conferir(json: &str, atual: &str) -> Result<Option<Novidade>> {
    verificar_com(&publica(), LANCAMENTOS, json.as_bytes(), &assinar(json), atual, NOME)
}

/// Deleted on drop, permissions restored.
struct Pasta(PathBuf);

impl Pasta {
    fn nova() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("atualiza-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn arquivo(&self, nome: &str, conteudo: &str) -> PathBuf {
        let p = self.0.join(nome);
        fs::write(&p, conteudo).unwrap();
        p
    }
    fn nomes(&self) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }
}

impl Drop for Pasta {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Loopback HTTP server: `rota(path, port)` gives the raw bytes of the answer, then the connection closes.
fn servidor(rota: impl Fn(&str, u16) -> Vec<u8> + Send + 'static) -> String {
    let ouvinte = TcpListener::bind("127.0.0.1:0").unwrap();
    let porta = ouvinte.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conexao in ouvinte.incoming() {
            let mut conexao = conexao.unwrap();
            let mut pedido = Vec::new();
            let mut parte = [0; 1024];
            while !pedido.windows(4).any(|j| j == b"\r\n\r\n") {
                match conexao.read(&mut parte) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => pedido.extend_from_slice(&parte[..n]),
                }
            }
            let pedido = String::from_utf8_lossy(&pedido);
            let caminho = pedido.split(' ').nth(1).unwrap_or("");
            // The client may hang up first (too big a body): not an error here.
            let _ = conexao.write_all(&rota(caminho, porta));
        }
    });
    format!("http://127.0.0.1:{porta}")
}

fn resposta(cabecalho: &str, corpo: &[u8]) -> Vec<u8> {
    let mut r = format!("HTTP/1.1 {cabecalho}\r\nConnection: close\r\n\r\n").into_bytes();
    r.extend_from_slice(corpo);
    r
}

fn ok(corpo: &[u8]) -> Vec<u8> {
    resposta(&format!("200 OK\r\nContent-Length: {}", corpo.len()), corpo)
}

fn novidade(base: &str) -> Novidade {
    let json = bom("1.0.0");
    verificar_com(&publica(), base, json.as_bytes(), &assinar(&json), "0.9.0", NOME).unwrap().unwrap()
}

#[test]
fn aceita_par_feito_pelo_openssl() {
    let publica = de_hex(PUB_OPENSSL).unwrap();
    let sig = [de_hex(SIG_OPENSSL[0]).unwrap(), de_hex(SIG_OPENSSL[1]).unwrap()].concat();
    let n = verificar_com(&publica, LANCAMENTOS, JSON_OPENSSL.as_bytes(), &sig, "0.3.0", NOME).unwrap().unwrap();
    assert_eq!((n.versao(), n.tamanho()), ("9.9.9", 22));
    assert_eq!(n.url, "https://github.com/kaykechico/mkv-live/releases/download/v9.9.9/mkv-live-linux-x86_64");
    // The public entry point trusts only the built-in key.
    assert!(matches!(verificar(JSON_OPENSSL.as_bytes(), &sig, "0.3.0", NOME), Err(Erro::Assinatura)));
}

#[test]
fn marca_da_versao() {
    assert_eq!(marca!(), concat!("mkv-live/", env!("CARGO_PKG_VERSION"), ";"));
}

#[test]
fn chave_embutida_e_valida() {
    VerifyingKey::from_bytes(&de_hex(CHAVE).unwrap()).unwrap();
}

#[test]
fn assinatura_errada_ou_json_alterado() {
    let json = bom("1.0.0");
    let ruim = |json: &[u8], sig: &[u8]| {
        matches!(verificar_com(&publica(), LANCAMENTOS, json, sig, "0.9.0", NOME), Err(Erro::Assinatura))
    };
    assert!(ruim(json.as_bytes(), &assinar(&bom("1.0.1"))), "assinatura de outro arquivo");
    assert!(ruim(json.as_bytes(), &SigningKey::from_bytes(&[8; 32]).sign(json.as_bytes()).to_bytes()), "outra chave");
    assert!(ruim(json.as_bytes(), &assinar(&json)[..63]), "curta");
    assert!(ruim(json.as_bytes(), b""), "vazia");
    for i in [0, json.find("1.0.0").unwrap(), json.len() - 1] {
        let mut alterado = json.clone().into_bytes();
        alterado[i] ^= 1;
        assert!(ruim(&alterado, &assinar(&json)), "byte {i}");
    }
}

#[test]
fn so_versao_estritamente_maior() {
    for (nova, atual) in [("1.2.3", "1.2.3"), ("1.2.2", "1.2.3"), ("0.9.9", "0.10.0"), ("1.9.9", "2.0.0")] {
        assert!(conferir(&bom(nova), atual).unwrap().is_none(), "{nova} sobre {atual}");
    }
    for (nova, atual) in [("1.2.4", "1.2.3"), ("0.10.0", "0.9.9"), ("2.0.0", "1.9.9")] {
        assert!(conferir(&bom(nova), atual).unwrap().is_some(), "{nova} sobre {atual}");
    }
}

#[test]
fn versao_malformada() {
    for torta in ["", "1.0", "1.0.0.0", "v1.0.0", "1.0.0-rc1", "1.0.+1", "1..0", "1.0.99999999999999999999"] {
        assert!(conferir(&bom(torta), "0.1.0").is_err(), "no manifesto: {torta:?}");
        assert!(conferir(&bom("1.0.0"), torta).is_err(), "atual: {torta:?}");
    }
}

#[test]
fn manifesto_errado() {
    let s = soma(PROGRAMA);
    for json in [
        manifesto("outro", "1.0.0", &s, "13"),
        manifesto("mkv-live", "1.0.0", &s, "0"),
        manifesto("mkv-live", "1.0.0", &s, "-1"),
        manifesto("mkv-live", "1.0.0", &s, "\"13\""),
        manifesto("mkv-live", "1.0.0", &s, &(MAX_PROGRAMA + 1).to_string()),
        manifesto("mkv-live", "1.0.0", &s[..62], "13"),
        manifesto("mkv-live", "1.0.0", &format!("+1{}", &s[2..]), "13"),
        "não é json".into(),
        "{}".into(),
    ] {
        assert!(matches!(conferir(&json, "0.9.0"), Err(Erro::Invalido(_))), "{json}");
    }
    assert!(conferir(&manifesto("mkv-live", "1.0.0", &s, &MAX_PROGRAMA.to_string()), "0.9.0").unwrap().is_some());
    let json = bom("1.0.0");
    let sem_nome = verificar_com(&publica(), LANCAMENTOS, json.as_bytes(), &assinar(&json), "0.9.0", "outro-nome");
    assert!(matches!(sem_nome, Err(Erro::Invalido(_))));
}

fn servir_manifesto(json: String, sig: Vec<u8>) -> String {
    servidor(move |caminho, _| match caminho {
        "/atualizacao.json" => ok(json.as_bytes()),
        "/atualizacao.json.sig" => ok(&sig),
        _ => resposta("404 Not Found\r\nContent-Length: 0", b""),
    })
}

#[tokio::test]
async fn procura_no_servidor() {
    let json = bom("1.0.0");
    let base = servir_manifesto(json.clone(), assinar(&json));
    let n = procurar_em(&base, &base, &publica(), "0.9.0", NOME).await.unwrap().unwrap();
    assert_eq!(n.url, format!("{base}/download/v1.0.0/{NOME}"));
    assert!(procurar_em(&base, &base, &publica(), "1.0.0", NOME).await.unwrap().is_none());
}

#[tokio::test]
async fn procura_recusa_resposta_grande_ou_ausente() {
    let grande = format!("{}{}", bom("1.0.0"), " ".repeat(64 * 1024));
    let base = servir_manifesto(grande.clone(), assinar(&grande));
    assert!(matches!(procurar_em(&base, &base, &publica(), "0.9.0", NOME).await, Err(Erro::Invalido(_))));

    let json = bom("1.0.0");
    let mut sig = assinar(&json);
    sig.push(0);
    let base = servir_manifesto(json, sig);
    assert!(matches!(procurar_em(&base, &base, &publica(), "0.9.0", NOME).await, Err(Erro::Invalido(_))));

    let base = servidor(|_, _| resposta("404 Not Found\r\nContent-Length: 0", b""));
    assert!(matches!(procurar_em(&base, &base, &publica(), "0.9.0", NOME).await, Err(Erro::Rede(_))));
}

#[tokio::test]
async fn baixa_o_programa_pronto_para_rodar() {
    let base = servidor(|caminho, _| {
        assert_eq!(caminho, format!("/download/v1.0.0/{NOME}"));
        ok(PROGRAMA)
    });
    let pasta = Pasta::nova();
    // Left behind by a run that was killed, and a previous download.
    pasta.arquivo("novo.parte-em-andamento", "outro download");
    let velha = pasta.arquivo("novo.parte-abandonada", "resto");
    let ha_duas_horas = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    fs::File::options().write(true).open(velha).unwrap().set_modified(ha_duas_horas).unwrap();
    let destino = pasta.arquivo("novo", "velho");
    baixar(&novidade(&base), &destino).await.unwrap();
    assert_eq!(fs::read(&destino).unwrap(), PROGRAMA);
    assert_eq!(pasta.nomes(), ["novo", "novo.parte-em-andamento"]);
    // Private until `trocar` gives it the program's mode.
    #[cfg(unix)]
    assert_eq!(modo(&destino), 0o600);
}

#[cfg(unix)]
fn modo(caminho: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(caminho).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
#[test]
fn troca_mantem_o_modo_do_programa() {
    use std::os::unix::fs::PermissionsExt;
    let pasta = Pasta::nova();
    // The owner can always run it, and set-uid is not carried over.
    for (antes, depois) in [(0o750, 0o750), (0o644, 0o744), (0o4755, 0o755)] {
        let atual = pasta.arquivo("mkv-live", "velho");
        fs::set_permissions(&atual, fs::Permissions::from_mode(antes)).unwrap();
        let novo = pasta.arquivo("novo", "novo");
        fs::set_permissions(&novo, fs::Permissions::from_mode(0o600)).unwrap();
        trocar(&novo, &atual).unwrap();
        assert_eq!(modo(&atual), depois, "{antes:o}");
    }
}

#[test]
fn troca_que_falha_nao_larga_o_novo() {
    let pasta = Pasta::nova();
    // What cannot be swapped: on Unix a folder stands where the program should be, on Windows nothing does.
    let atual = pasta.0.join("mkv-live");
    #[cfg(unix)]
    fs::create_dir_all(atual.join("dentro")).unwrap();
    let novo = pasta.arquivo("novo", "novo");
    assert!(trocar(&novo, &atual).is_err());
    assert!(!novo.exists());
}

#[test]
fn renomear_insiste_por_um_tempo() {
    let mut vezes = 0;
    let ocupado = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
    insistir(|| {
        vezes += 1;
        if vezes < 3 { ocupado() } else { Ok(()) }
    })
    .unwrap();
    assert_eq!(vezes, 3);

    vezes = 0;
    let inicio = Instant::now();
    assert!(insistir(|| {
        vezes += 1;
        ocupado()
    })
    .is_err());
    assert!(vezes > 3 && inicio.elapsed() > Duration::from_millis(1500) && inicio.elapsed() < Duration::from_secs(5));

    vezes = 0;
    assert!(insistir(|| {
        vezes += 1;
        Err(io::Error::from(io::ErrorKind::NotFound))
    })
    .is_err());
    assert_eq!(vezes, 1, "o que não existe não vai aparecer");
}

#[cfg(windows)]
#[test]
fn arquivo_em_uso_nao_e_falta_de_permissao() {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    for codigo in [32, 33] {
        assert!(matches!(Erro::from(io::Error::from_raw_os_error(codigo)), Erro::EmUso));
    }
}

#[tokio::test]
async fn producao_so_aceita_https() {
    let producao = montar_cliente(false).unwrap();
    let erro = producao.get("http://127.0.0.1:9/").send().await.unwrap_err();
    assert!(erro.is_builder(), "{erro:?}");
}

#[tokio::test]
async fn download_ruim_nao_deixa_nada() {
    let mut trocado = PROGRAMA.to_vec();
    trocado[0] ^= 1;
    let maior = [PROGRAMA, b"x"].concat();
    let casos = [
        ("hash errado", ok(&trocado)),
        ("content-length maior", ok(&maior)),
        ("content-length menor", ok(&PROGRAMA[1..])),
        ("sem content-length, maior", resposta("200 OK", &maior)),
        ("sem content-length, menor", resposta("200 OK", &PROGRAMA[1..])),
        ("corte no meio", resposta(&format!("200 OK\r\nContent-Length: {}", PROGRAMA.len()), &PROGRAMA[..5])),
        ("erro do servidor", resposta("500 Erro\r\nContent-Length: 13", PROGRAMA)),
    ];
    for (caso, bruto) in casos {
        let base = servidor(move |_, _| bruto.clone());
        let pasta = Pasta::nova();
        assert!(baixar(&novidade(&base), &pasta.0.join("novo")).await.is_err(), "{caso}");
        assert!(pasta.nomes().is_empty(), "{caso}: {:?}", pasta.nomes());
    }
}

#[tokio::test]
async fn redirecionamento_so_para_endereco_seguro() {
    // Under test only 127.0.0.1 passes without HTTPS; "localhost" stands for any plain http address.
    let para = |host: &'static str| {
        servidor(move |caminho, porta| match caminho {
            "/fim" => ok(PROGRAMA),
            _ => resposta(&format!("302 Found\r\nLocation: http://{host}:{porta}/fim\r\nContent-Length: 0"), b""),
        })
    };
    let pasta = Pasta::nova();
    let destino = pasta.0.join("novo");
    baixar(&novidade(&para("127.0.0.1")), &destino).await.unwrap();
    fs::remove_file(&destino).unwrap();
    assert!(matches!(baixar(&novidade(&para("localhost")), &destino).await, Err(Erro::Rede(e)) if e.is_redirect()));
    assert!(pasta.nomes().is_empty());
    assert!(!seguro(&reqwest::Url::parse("http://github.com/x").unwrap()));
}

#[tokio::test]
async fn redirecionamento_sem_fim_para() {
    let base = servidor(|_, porta| {
        resposta(&format!("302 Found\r\nLocation: http://127.0.0.1:{porta}/de-novo\r\nContent-Length: 0"), b"")
    });
    let pasta = Pasta::nova();
    assert!(matches!(baixar(&novidade(&base), &pasta.0.join("novo")).await, Err(Erro::Rede(e)) if e.is_redirect()));
}

#[test]
fn troca_o_programa() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv-live", "velho");
    trocar(&pasta.arquivo("novo", "novo"), &atual).unwrap();
    assert_eq!(fs::read_to_string(&atual).unwrap(), "novo");
    assert!(trocar(&pasta.0.join("nao-existe"), &atual).is_err());
    assert_eq!(fs::read_to_string(&atual).unwrap(), "novo");
}

// The Windows way (the running .exe can be renamed, not replaced), exercised on any system.
#[test]
fn troca_afastando_o_antigo() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv.exe", "velho");
    // One that cannot be removed, as when another copy still runs from it: it must not block the next swap.
    fs::create_dir_all(pasta.0.join("mkv.exe.antigo/preso")).unwrap();
    for (novo, antigo) in [("novo", "velho"), ("mais novo", "novo")] {
        trocar_afastando(&pasta.arquivo("novo", novo), &atual).unwrap();
        assert_eq!(fs::read_to_string(&atual).unwrap(), novo);
        assert!(pasta.nomes().iter().any(|n| fs::read_to_string(pasta.0.join(n)).is_ok_and(|c| c == antigo)));
    }
    assert_eq!(pasta.nomes().len(), 4, "{:?}", pasta.nomes());
    apagar_antigos(&atual);
    assert_eq!(pasta.nomes(), ["mkv.exe", "mkv.exe.antigo"]);
}

#[test]
fn falha_ao_desfazer_guarda_o_antigo() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv.exe", "velho");
    let novo = pasta.arquivo("novo", "novo");
    let vezes = std::cell::Cell::new(0);
    // The first rename (program aside) works, the new one and the way back do not.
    let resultado = trocar_afastando_com(&novo, &atual, |de, para| {
        vezes.set(vezes.get() + 1);
        if vezes.get() == 1 { fs::rename(de, para) } else { Err(io::Error::other("preso")) }
    });
    assert!(resultado.is_err());
    assert_eq!(vezes.get(), 3);
    // With no program at its place, the one set aside is the only copy: not to be removed.
    apagar_antigos(&atual);
    let guardado = pasta.nomes().into_iter().find(|n| n.starts_with("mkv.exe.antigo")).unwrap();
    assert_eq!(fs::read_to_string(pasta.0.join(guardado)).unwrap(), "velho");
}

/// Only the names `trocar` makes are removed, and only on Windows, where it makes them: a backup someone made
/// by hand stays.
#[test]
fn so_apaga_o_antigo_que_criou() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv.exe", "novo");
    let guardados = [
        "mkv.exe.antigo",
        "mkv.exe.antigo-backup",
        "mkv.exe.antigo-2026-12-24",
        "mkv.exe.antigo-1-2-3",
        "mkv.exe.antigo-7-1798000000000000000-0 (copia)",
        "mkv.exe.antigos",
    ];
    for nome in guardados {
        pasta.arquivo(nome, "meu");
    }
    let nosso = pasta.arquivo(&format!("mkv.exe.antigo-{}", unico()), "velho");
    limpar_antigo(&atual);
    assert_eq!(nosso.exists(), !cfg!(windows));
    apagar_antigos(&atual);
    let mut esperado: Vec<_> = guardados.into_iter().chain(["mkv.exe"]).collect();
    esperado.sort();
    assert_eq!(pasta.nomes(), esperado);
}

#[test]
fn falha_no_segundo_passo_desfaz() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv.exe", "velho");
    assert!(trocar_afastando(&pasta.0.join("nao-existe"), &atual).is_err());
    assert_eq!(fs::read_to_string(&atual).unwrap(), "velho");
    assert_eq!(pasta.nomes(), ["mkv.exe"]);
}

#[cfg(unix)]
#[tokio::test]
async fn pasta_sem_escrita() {
    use std::os::unix::fs::PermissionsExt;
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv-live", "velho");
    let novo = pasta.arquivo("novo", "novo");
    fs::set_permissions(&pasta.0, fs::Permissions::from_mode(0o500)).unwrap();
    // Root writes anywhere: nothing to test.
    if fs::write(pasta.0.join("sonda"), "").is_ok() {
        return;
    }
    assert!(matches!(trocar(&novo, &atual), Err(Erro::SemPermissao)));
    assert!(matches!(trocar_afastando(&novo, &atual), Err(Erro::SemPermissao)));
    let base = servidor(|_, _| ok(PROGRAMA));
    assert!(matches!(baixar(&novidade(&base), &pasta.0.join("baixado")).await, Err(Erro::SemPermissao)));
    assert_eq!(fs::read_to_string(&atual).unwrap(), "velho");
}

#[cfg(target_os = "linux")]
#[test]
fn caminho_apos_a_troca_e_por_link() {
    let pasta = Pasta::nova();
    let atual = pasta.arquivo("mkv-live", "novo");
    let eu = pasta.arquivo("eu", "o que roda");
    let marcado = pasta.0.join("mkv-live (deleted)");
    assert_eq!(resolver(marcado.clone(), &eu).unwrap(), atual);
    // Someone else's file under that very name (shared sticky folder) is not the program.
    pasta.arquivo("mkv-live (deleted)", "armadilha");
    assert_eq!(resolver(marcado, &eu).unwrap(), atual);
    // A program really called like that is kept.
    let de_verdade = pasta.arquivo("x (deleted)", "");
    assert_eq!(resolver(de_verdade.clone(), &de_verdade).unwrap(), de_verdade);
    let link = pasta.0.join("atalho");
    std::os::unix::fs::symlink(&atual, &link).unwrap();
    assert_eq!(resolver(link, &eu).unwrap(), fs::canonicalize(&atual).unwrap());
    assert!(caminho_do_programa().unwrap().is_file());
}

// Outside the suite (needs the internet): `cargo test -- --ignored` shows that TLS and GitHub's redirects work.
#[tokio::test]
#[ignore = "rede externa"]
async fn github_de_verdade() {
    match procurar("999.0.0", NOME).await {
        Ok(None) => {}
        // No release carries the manifest yet: TLS was fine and the answer came from the server.
        Err(Erro::Rede(e)) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {}
        outro => panic!("{outro:?}"),
    }
}

/// End to end on Linux: a running program updates itself from a loopback release, and what is reopened from
/// its path is the new one. The pretend program is this test binary, copied to a folder of its own.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn programa_em_execucao_se_troca() {
    const PEDIDO: &str = "ATUALIZA_TESTE_BASE";
    if let Ok(base) = std::env::var(PEDIDO) {
        let eu = caminho_do_programa().unwrap();
        let n = procurar_em(&base, &base, &publica(), "0.9.0", NOME).await.unwrap().unwrap();
        let novo = eu.with_extension("novo");
        baixar(&n, &novo).await.unwrap();
        trocar(&novo, &eu).unwrap();
        // The file it runs from is gone; the path still names the program.
        assert_eq!(caminho_do_programa().unwrap(), eu);
        assert!(std::process::Command::new(eu).status().unwrap().success());
        return;
    }
    const NOVO: &[u8] = b"#!/bin/sh\necho novo > \"$0.saida\"\n";
    let json = manifesto("mkv-live", "1.0.0", &soma(NOVO), &NOVO.len().to_string());
    let sig = assinar(&json);
    let base = servidor(move |caminho, _| match caminho {
        "/atualizacao.json" => ok(json.as_bytes()),
        "/atualizacao.json.sig" => ok(&sig),
        _ => ok(NOVO),
    });
    let pasta = Pasta::nova();
    let programa = pasta.0.join("mkv-live");
    fs::copy(std::env::current_exe().unwrap(), &programa).unwrap();
    let filho = std::process::Command::new(&programa)
        .args(["testes::programa_em_execucao_se_troca", "--exact"])
        .env(PEDIDO, base)
        .output()
        .unwrap();
    assert!(filho.status.success(), "{}", String::from_utf8_lossy(&filho.stdout));
    assert_eq!(fs::read_to_string(pasta.0.join("mkv-live.saida")).unwrap(), "novo\n");
    assert_eq!(pasta.nomes(), ["mkv-live", "mkv-live.saida"]);
}
