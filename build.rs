//! Compilation pour Windows : icône et fiche de version (nom, version, licence) inscrites dans
//! l'exécutable, que l'explorateur affiche (icône du fichier, Propriétés › Détails). Rien pour les
//! autres systèmes, dont les exécutables n'ont pas de place pour elles.
//!
//! La ressource est compilée par `windres` (MinGW) en fichier objet, lié par tout éditeur de liens,
//! si l'outil est là ; sinon par zig (`zig rc`) en fichier de ressources, que lie l'éditeur de
//! liens de zig, utilisé dans ce cas (CI, compilation locale sans Docker).

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "src/icon.rs"]
mod icon;

/// Tailles de l'icône : petites icônes, barre des tâches, grandes icônes de l'explorateur.
const SIZES: [usize; 5] = [16, 24, 32, 48, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let ico = out.join("icon.ico");
    std::fs::write(&ico, ico_file()).expect("icône");
    let rc = out.join("resources.rc");
    std::fs::write(&rc, resources(&ico)).expect("ressources");
    match compile(&rc, &out) {
        Some(object) => println!("cargo:rustc-link-arg-bins={}", object.display()),
        None => println!("cargo:warning=ni windres ni zig : exécutable sans icône ni fiche de version"),
    }
}

/// Fichier d'icône : une image 32 bits (BGRA, de bas en haut, et masque vide) par taille.
fn ico_file() -> Vec<u8> {
    let images: Vec<Vec<u8>> = SIZES.iter().map(|&size| dib(size)).collect();
    let mut file = Vec::new();
    file.extend(0u16.to_le_bytes());
    file.extend(1u16.to_le_bytes()); // icône
    file.extend((SIZES.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * SIZES.len();
    for (size, image) in SIZES.iter().zip(&images) {
        // 0 : 256 pixels.
        let side = if *size >= 256 { 0 } else { *size as u8 };
        file.extend([side, side, 0, 0]);
        file.extend(1u16.to_le_bytes()); // plans
        file.extend(32u16.to_le_bytes()); // bits par pixel
        file.extend((image.len() as u32).to_le_bytes());
        file.extend((offset as u32).to_le_bytes());
        offset += image.len();
    }
    for image in images {
        file.extend(image);
    }
    file
}

/// Image d'une taille : en-tête (hauteur doublée pour le masque), couleurs, masque.
fn dib(size: usize) -> Vec<u8> {
    let rgba = icon::rgba(size);
    let mask_row = size.div_ceil(32) * 4;
    let mut image = Vec::new();
    image.extend(40u32.to_le_bytes());
    image.extend((size as i32).to_le_bytes());
    image.extend((2 * size as i32).to_le_bytes());
    image.extend(1u16.to_le_bytes());
    image.extend(32u16.to_le_bytes());
    image.extend([0; 24]); // sans compression, tailles et palette implicites
    for row in (0..size).rev() {
        for pixel in rgba[row * size * 4..(row + 1) * size * 4].chunks(4) {
            image.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    image.resize(image.len() + mask_row * size, 0);
    image
}

/// Script de ressources : l'icône, et la fiche de version tirée de Cargo.toml (le numéro d'une
/// version publiée par la CI y est déjà).
fn resources(ico: &Path) -> String {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let name = env("CARGO_PKG_NAME");
    let version = env("CARGO_PKG_VERSION");
    let numbers = ["MAJOR", "MINOR", "PATCH"].map(|part| env(&format!("CARGO_PKG_VERSION_{part}")));
    let numbers = format!("{},0", numbers.join(","));
    let ico = ico.display().to_string().replace('\\', "/");
    let strings = [
        ("FileDescription", name.as_str()),
        ("FileVersion", &version),
        ("InternalName", &name),
        ("LegalCopyright", &env("CARGO_PKG_LICENSE")),
        ("OriginalFilename", &format!("{name}.exe")),
        ("ProductName", &name),
        ("ProductVersion", &version),
    ]
    .map(|(key, value)| format!("      VALUE \"{key}\", \"{value}\"\n"))
    .concat();
    // Système : Windows 32 bits et plus (0x40004) ; type : application (0x1) ; textes en anglais
    // des États-Unis (0x409) et Unicode (1200, 0x4B0).
    format!(
        "1 ICON \"{ico}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {numbers}\n\
         PRODUCTVERSION {numbers}\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         BEGIN\n\
         \x20 BLOCK \"StringFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   BLOCK \"040904B0\"\n\
         \x20   BEGIN\n\
         {strings}\
         \x20   END\n\
         \x20 END\n\
         \x20 BLOCK \"VarFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   VALUE \"Translation\", 0x409, 1200\n\
         \x20 END\n\
         END\n"
    )
}

/// Fichier à lier : objet de `windres`, ou ressource compilée de zig.
fn compile(rc: &Path, out: &Path) -> Option<PathBuf> {
    let windres = ["x86_64-w64-mingw32-windres", "windres"].into_iter().find(|tool| {
        Command::new(tool)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    if let Some(windres) = windres {
        let object = out.join("resources.o");
        let ok = Command::new(windres)
            .args(["-O", "coff", "-i"])
            .arg(rc)
            .arg("-o")
            .arg(&object)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "windres a échoué");
        return Some(object);
    }
    let res = out.join("resources.res");
    let status = Command::new("zig")
        .args(["rc", "/:no-preprocess", "--"])
        .arg(rc)
        .arg(&res)
        .status()
        .ok()?;
    assert!(status.success(), "zig rc a échoué");
    Some(res)
}
