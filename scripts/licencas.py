#!/usr/bin/env python3
"""Gera dist/THIRD-PARTY-LICENSES.txt, os avisos de terceiros que acompanham os binarios.

Usa so a biblioteca padrao e o que o cargo ja baixou (rode depois de compilar os tres alvos).
"""

import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

RAIZ = Path(__file__).resolve().parent.parent
ALVOS = [
    ("Linux", "Cargo.toml", "x86_64-unknown-linux-gnu"),
    ("Windows", "Cargo.toml", "x86_64-pc-windows-msvc"),
    ("Android", "android/rust/Cargo.toml", "aarch64-linux-android"),
]
NOME_DE_LICENCA = re.compile(r"(?i)(licen[cs]e|copying|copyright|notice|unlicense|patents)([-._].*)?$")
RISCA = "=" * 78


def usadas(meta):
    """Os pacotes alcancados a partir da raiz por dependencias normais (sem dev e sem build)."""
    nos = {n["id"]: n for n in meta["resolve"]["nodes"]}
    vistos, fila = set(), [meta["resolve"]["root"]]
    while fila:
        i = fila.pop()
        if i not in vistos:
            vistos.add(i)
            fila += [d["pkg"] for d in nos[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    return [p for p in meta["packages"] if p["id"] in vistos]


def nosso(pacote):
    """Codigo deste repositorio; os forks em vendor/ e o gles-yuv (do iroh-live) sao de terceiros."""
    pasta = Path(pacote["manifest_path"]).parent
    return pasta.is_relative_to(RAIZ) and not pasta.is_relative_to(RAIZ / "vendor") and pacote["name"] != "gles-yuv"


def arquivos_de_licenca(pacote):
    pasta = Path(pacote["manifest_path"]).parent
    if pacote["name"] == "gles-yuv":
        return sorted((RAIZ / "android").glob("LICENSE-*"))
    achados = {
        a for a in pasta.rglob("*")
        if a.is_file() and NOME_DE_LICENCA.match(a.name)
        and a.suffix not in (".rs", ".yml", ".yaml") and ".github" not in a.parts
    }
    if pacote["license_file"]:
        achados.add(pasta / pacote["license_file"])
    if pacote["name"] == "epaint_default_fonts":
        achados |= set((pasta / "fonts").glob("*.txt"))
    # Num repositorio git com varios crates, os textos ficam na raiz do checkout.
    if not achados and (pacote["source"] or "").startswith("git+"):
        for acima in pasta.parents:
            achados = {a for a in acima.iterdir() if a.is_file() and NOME_DE_LICENCA.match(a.name)}
            if achados or (acima / ".git").exists():
                break
    return sorted(achados)


def agrupar(pares):
    """[(quem, texto)] -> [(quems, texto)], juntando textos que so diferem em espacos."""
    grupos = {}
    for quem, texto in pares:
        quems, _ = grupos.setdefault(" ".join(texto.split()), ([], texto))
        if quem not in quems:
            quems.append(quem)
    return list(grupos.values())


def ids(expressao):
    """Os identificadores SPDX de uma expressao de licenca."""
    return [t for t in re.findall(r"[A-Za-z0-9.+-]+", expressao or "") if t not in ("OR", "AND", "WITH")]


def bibliotecas_gradle():
    with open(RAIZ / "android/gradle/libs.versions.toml", "rb") as f:
        catalogo = tomllib.load(f)
    gradle = (RAIZ / "android/app/build.gradle.kts").read_text(encoding="utf-8")
    linhas = []
    for alias in re.findall(r"^\s*implementation\((?:platform\()?libs\.([\w.]+)", gradle, re.M):
        lib = catalogo["libraries"][alias.replace(".", "-")]
        versao = catalogo["versions"].get(lib.get("version", {}).get("ref"), "versao do compose-bom")
        linhas.append(f"- {lib['group']}:{lib['name']} {versao} (Apache-2.0)")
    assert linhas, "nenhuma biblioteca achada em android/app/build.gradle.kts"
    kotlin = catalogo["versions"]["kotlin"]
    return linhas + [f"- org.jetbrains.kotlin:kotlin-stdlib {kotlin} (Apache-2.0)"]


def autoteste():
    assert [q for q, _ in agrupar([("a", "X  y"), ("b", "X y\n"), ("c", "z")])] == [["a", "b"], ["c"]]
    assert ids("(MIT OR Apache-2.0) AND OFL-1.1") == ["MIT", "Apache-2.0", "OFL-1.1"]


def ler(arquivo):
    return Path(arquivo).read_text(encoding="utf-8", errors="replace").strip()


def pacotes():
    """{(nome, versao): (pacote, sistemas)} das dependencias de terceiros dos tres alvos."""
    todos = {}
    for sistema, manifesto, alvo in ALVOS:
        saida = subprocess.run(
            ["cargo", "metadata", "--offline", "--locked", "--format-version", "1",
             "--filter-platform", alvo, "--manifest-path", str(RAIZ / manifesto)],
            capture_output=True, text=True, encoding="utf-8",
        )
        if saida.returncode:
            sys.exit(f"ERRO: cargo metadata ({sistema}):\n{saida.stderr}")
        for p in usadas(json.loads(saida.stdout)):
            if not nosso(p):
                todos.setdefault((p["name"], p["version"]), (p, []))[1].append(sistema)
    return todos


def gerar():
    todos = pacotes()
    saida = [
        "MKV Live: avisos de terceiros",
        "",
        "O MKV Live e distribuido sob GPL-3.0-only (texto no arquivo LICENSE do repositorio,",
        "https://github.com/kaykechico/mkv-live). Os binarios incluem os componentes abaixo,",
        "cada um sob a sua licenca. O app Android deriva do demo do iroh-live,",
        "Copyright 2025 N0, INC. (MIT OR Apache-2.0).",
        "",
        RISCA, "Componentes Rust (nome, versao, licenca, sistemas, endereco)", RISCA,
    ]
    textos, sem_texto, mpl = [], [], []
    for (nome, versao), (p, sistemas) in sorted(todos.items()):
        quem = f"{nome} {versao}"
        endereco = p["repository"] or f"https://crates.io/crates/{nome}/{versao}"
        saida.append(f"- {quem} | {p['license'] or 'ver texto'} | {', '.join(sistemas)} | {endereco}")
        if "MPL-2.0" in ids(p["license"]):
            fonte = f"https://static.crates.io/crates/{nome}/{nome}-{versao}.crate"
            mpl.append(f"- {quem}: fonte em {fonte} ({endereco})")
        arquivos = arquivos_de_licenca(p)
        textos += [(quem, ler(a)) for a in arquivos]
        if not arquivos:
            sem_texto.append((quem, p))

    openh264 = [p for (n, _), (p, _) in todos.items() if n == "openh264-sys2"]
    assert openh264, "openh264-sys2 fora das dependencias"
    cisco = Path(openh264[0]["manifest_path"]).parent / "upstream/LICENSE"
    assert cisco.is_file(), f"falta o texto do OpenH264: {cisco}"
    saida += ["", RISCA, "OpenH264 (Cisco)", RISCA,
              "Compilado do fonte que acompanha o openh264-sys2: https://github.com/cisco/openh264", "", ler(cisco)]

    saida += ["", RISCA, "Codigo sob MPL-2.0 (sem modificacoes) e onde obter o fonte", RISCA, *mpl]

    saida += ["", RISCA, "Fontes (SIL Open Font License 1.1)", RISCA,
              "Inter e Big Shoulders Display, em todos os sistemas; no PC, tambem Hack e Noto Emoji",
              "(textos junto do epaint_default_fonts, abaixo)."]
    for arquivo in ("assets/fonts/OFL.txt", "assets/fonts/OFL-BigShoulders.txt",
                    "android/app/src/main/assets/licenses/OFL.txt"):
        saida += ["", f"--- {arquivo}", ler(RAIZ / arquivo)]

    saida += ["", RISCA, "Bibliotecas Android diretas (Gradle)", RISCA,
              "Trazem dependencias proprias, tambem Apache-2.0.", *bibliotecas_gradle()]
    apache = ler(RAIZ / "android/LICENSE-APACHE")
    textos.append(("bibliotecas Android do Gradle", apache))

    saida += ["", RISCA, "Textos de licenca e avisos", RISCA]
    for quems, texto in agrupar(textos):
        saida += ["", "-" * 78, "Usado por: " + ", ".join(quems), "-" * 78, texto]

    saida += ["", RISCA, "Crates publicados sem arquivo de licenca", RISCA]
    padrao = set()
    for quem, p in sem_texto:
        autores = "; ".join(p["authors"]) or "nao declarados"
        saida.append(f"- {quem} | {p['license']} | autores: {autores}")
        padrao |= set(ids(p["license"]))
    for ident in sorted(padrao):
        arquivo = Path("/usr/share/licenses/spdx") / f"{ident}.txt"
        if arquivo.is_file():
            saida += ["", "-" * 78, f"Texto padrao: {ident}", "-" * 78, ler(arquivo)]

    saida += ["", RISCA, "MKV Live: GNU General Public License, versao 3", RISCA, ler(RAIZ / "LICENSE")]

    destino = RAIZ / "dist/THIRD-PARTY-LICENSES.txt"
    destino.parent.mkdir(exist_ok=True)
    destino.write_text("\n".join(saida) + "\n", encoding="utf-8")
    print(f"Pronto: dist/{destino.name} ({len(todos)} crates, {len(mpl)} MPL-2.0, "
          f"{len(sem_texto)} sem arquivo de licenca)")
    # Licencas sem nenhum texto no arquivo, para conferir a mao.
    for quem, p in sem_texto:
        if not any((Path("/usr/share/licenses/spdx") / f"{i}.txt").is_file() for i in ids(p["license"])):
            print(f"AVISO: sem texto para {quem} ({p['license']})")


if __name__ == "__main__":
    autoteste()
    gerar()
