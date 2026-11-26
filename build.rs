//! アイコン（assets/fdmodoki.ico）を exe に埋め込む。
//! rc.exe を使わず .res を直接作ってリンカに渡す（Windows SDK の場所に左右されない）

use std::path::PathBuf;

/// アイコングループのリソース ID（main.rs の APP_ICON と同じ）
const GROUP_ID: u16 = 1;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed=assets/fdmodoki.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let ico = std::fs::read("assets/fdmodoki.ico").expect("assets/fdmodoki.ico");
    let res = make_res(&ico);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("fdmodoki_icon.res");
    std::fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn u16le(v: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([v[i], v[i + 1]])
}
fn u32le(v: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([v[i], v[i + 1], v[i + 2], v[i + 3]])
}

/// .ico から .res（RT_ICON ごと + RT_GROUP_ICON 1 つ）を作る
fn make_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6 && u16le(ico, 0) == 0 && u16le(ico, 2) == 1, "ICO ファイルではありません");
    let n = u16le(ico, 4) as usize;
    let mut res = Vec::new();
    // 先頭は空のリソース（.res ファイルの印）
    push_res(&mut res, 0, 0, 0, &[]);
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(n as u16).to_le_bytes());
    for i in 0..n {
        let e = 6 + 16 * i;
        let size = u32le(ico, e + 8) as usize;
        let off = u32le(ico, e + 12) as usize;
        let id = (i + 1) as u16;
        push_res(&mut res, RT_ICON, id, 0x1010, &ico[off..off + size]);
        // GRPICONDIRENTRY：ICO の項目の最後（位置）を ID に置き換えたもの
        group.extend_from_slice(&ico[e..e + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_res(&mut res, RT_GROUP_ICON, GROUP_ID, 0x1030, &group);
    res
}

fn push_res(res: &mut Vec<u8>, ty: u16, name: u16, flags: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    res.extend_from_slice(&[0xFF, 0xFF]);
    res.extend_from_slice(&ty.to_le_bytes());
    res.extend_from_slice(&[0xFF, 0xFF]);
    res.extend_from_slice(&name.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
    res.extend_from_slice(&0u16.to_le_bytes()); // LanguageId（中立）
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while res.len() % 4 != 0 {
        res.push(0);
    }
}