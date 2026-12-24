// Windows: embute o icone, o nome e a versao no .exe. Linux: deixa o binario abrir em distros com glibc 2.34 e em processador antigo.
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let e = |nome, valor| env::var(nome).as_deref() == Ok(valor);
    if e("CARGO_CFG_TARGET_OS", "linux") && e("CARGO_CFG_TARGET_ENV", "gnu") && e("CARGO_CFG_TARGET_ARCH", "x86_64") {
        // As funcoes de src/glibc.rs.
        let math = [
            "acosf", "acoshf", "asinf", "atan2f", "cosh", "coshf", "fmod", "fmodf", "hypot", "hypotf", "log10f",
            "sinh", "sinhf", "sqrtf",
        ];
        let c23 = ["__isoc23_strtol", "__isoc23_strtoll", "__isoc23_strtoull"];
        // Sem funcao no lugar de proposito: a referencia fraca da std fica nula e ela usa o caminho antigo.
        // Fraca ou nao, o mold exige a GLIBC_2.39 dela e o programa nao abre numa glibc anterior.
        let pidfd = ["pidfd_getpid", "pidfd_spawnp"];
        for f in math.iter().chain(&c23).chain(&pidfd) {
            println!("cargo:rustc-link-arg=-Wl,--wrap={f}");
        }
        sem_nota_de_isa();
    }
    if !e("CARGO_CFG_TARGET_OS", "windows") {
        return;
    }
    let res = PathBuf::from(env::var("OUT_DIR").unwrap()).join("icon.res");
    let versao = env::var("CARGO_PKG_VERSION").unwrap();
    let st = Command::new("llvm-rc")
        .arg(format!("/DVERSAO={}", versao.replace('.', ",")))
        .arg(format!("/DVERSAO_TXT=\"{versao}\""))
        .args(["/FO"])
        .arg(&res)
        .arg("assets/icon.rc")
        .status()
        .expect("llvm-rc ausente (pacman -S llvm)");
    assert!(st.success(), "llvm-rc falhou");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

// O Scrt1.o de distros compiladas para x86-64-v3 (CachyOS) marca o binario inteiro como v3 e o carregador o recusa
// em processador sem AVX2. Liga com uma copia sem a nota; onde o original nao a tem, a copia sai igual.
fn sem_nota_de_isa() {
    let cc = env::var("RUSTC_LINKER").unwrap_or_else(|_| "cc".into());
    let achado = Command::new(cc)
        .arg("-print-file-name=Scrt1.o")
        .output()
        .expect("compilador C ausente");
    let original = String::from_utf8(achado.stdout).expect("caminho do Scrt1.o fora de UTF-8");
    let original = original.trim();
    println!("cargo:rerun-if-changed={original}");
    let dir = env::var("OUT_DIR").unwrap();
    let st = Command::new("objcopy")
        .arg("--remove-section=.note.gnu.property")
        .arg(original)
        .arg(format!("{dir}/Scrt1.o"))
        .status()
        .expect("objcopy ausente (pacote binutils)");
    assert!(st.success(), "objcopy falhou em {original}");
    println!("cargo:rustc-link-arg=-B{dir}/");
}
