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
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = std::fs::read("assets/fdmodoki.ico").expect("assets/fdmodoki.ico");
    let items = icon_resources(&ico);
    let dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // MSVC の link.exe は .res をそのまま読める。GNU の ld は読めないので、
    // .rsrc セクションを持つ COFF オブジェクト（windres が作るのと同じ形）にして渡す
    let out = if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let out = dir.join("fdmodoki_icon.res");
        std::fs::write(&out, make_res(&items)).unwrap();
        out
    } else {
        let machine = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("x86_64") => 0x8664,
            Ok("x86") => 0x014C,
            Ok("aarch64") => 0xAA64,
            _ => return,
        };
        let out = dir.join("fdmodoki_icon.o");
        std::fs::write(&out, make_coff(&items, machine)).unwrap();
        out
    };
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// 埋め込むリソース 1 つ（種類・ID・メモリフラグ・中身）
struct Item {
    ty: u16,
    id: u16,
    flags: u16,
    data: Vec<u8>,
}

fn u16le(v: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([v[i], v[i + 1]])
}
fn u32le(v: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([v[i], v[i + 1], v[i + 2], v[i + 3]])
}

/// .ico から RT_ICON ごと + RT_GROUP_ICON 1 つのリソースを作る（ID の順）
fn icon_resources(ico: &[u8]) -> Vec<Item> {
    assert!(ico.len() >= 6 && u16le(ico, 0) == 0 && u16le(ico, 2) == 1, "ICO ファイルではありません");
    let n = u16le(ico, 4) as usize;
    let mut items = Vec::new();
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(n as u16).to_le_bytes());
    for i in 0..n {
        let e = 6 + 16 * i;
        let size = u32le(ico, e + 8) as usize;
        let off = u32le(ico, e + 12) as usize;
        let id = (i + 1) as u16;
        items.push(Item { ty: RT_ICON, id, flags: 0x1010, data: ico[off..off + size].to_vec() });
        // GRPICONDIRENTRY：ICO の項目の最後（位置）を ID に置き換えたもの
        group.extend_from_slice(&ico[e..e + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    items.push(Item { ty: RT_GROUP_ICON, id: GROUP_ID, flags: 0x1030, data: group });
    items
}

/// .res ファイル（MSVC の link.exe 用）
fn make_res(items: &[Item]) -> Vec<u8> {
    let mut res = Vec::new();
    // 先頭は空のリソース（.res ファイルの印）
    push_res(&mut res, 0, 0, 0, &[]);
    for it in items {
        push_res(&mut res, it.ty, it.id, it.flags, &it.data);
    }
    res
}

/// .rsrc セクション 1 つだけの COFF オブジェクト（GNU ld 用）。
/// セクションの中は PE のリソースディレクトリ（種類 → ID → 言語 → データ項目）で、
/// データ項目の位置（RVA）はセクションのシンボルへの ADDR32NB 再配置で埋めてもらう
fn make_coff(items: &[Item], machine: u16) -> Vec<u8> {
    let dir_len = |n: usize| 16 + 8 * n;
    let mut types: Vec<u16> = items.iter().map(|i| i.ty).collect();
    types.sort();
    types.dedup();
    let of_type = |ty: u16| -> Vec<usize> {
        let mut v: Vec<usize> = (0..items.len()).filter(|&i| items[i].ty == ty).collect();
        v.sort_by_key(|&i| items[i].id);
        v
    };
    // 位置を先に決める：根、種類ごとのディレクトリ、言語ディレクトリ、データ項目、データ
    let mut pos = dir_len(types.len());
    let mut type_dir = Vec::new();
    for &ty in &types {
        type_dir.push(pos);
        pos += dir_len(of_type(ty).len());
    }
    let mut lang_dir = vec![0; items.len()];
    for &ty in &types {
        for i in of_type(ty) {
            lang_dir[i] = pos;
            pos += dir_len(1);
        }
    }
    let mut entry = vec![0; items.len()];
    for &ty in &types {
        for i in of_type(ty) {
            entry[i] = pos;
            pos += 16;
        }
    }
    let mut data_at = vec![0; items.len()];
    for &ty in &types {
        for i in of_type(ty) {
            pos = (pos + 7) & !7;
            data_at[i] = pos;
            pos += items[i].data.len();
        }
    }
    let size = (pos + 7) & !7;
    let mut sec = vec![0u8; size];
    let put16 = |b: &mut Vec<u8>, at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    // ディレクトリの見出し（ID で引く項目が n 個）と、その k 番目の項目
    let dir = |b: &mut Vec<u8>, at: usize, n: usize| put16(b, at + 14, n as u16);
    let ent = |b: &mut Vec<u8>, at: usize, k: usize, id: u32, to: u32| {
        put32(b, at + 16 + 8 * k, id);
        put32(b, at + 20 + 8 * k, to);
    };
    const SUBDIR: u32 = 0x8000_0000;
    dir(&mut sec, 0, types.len());
    let mut relocs = Vec::new();
    for (k, &ty) in types.iter().enumerate() {
        ent(&mut sec, 0, k, ty as u32, type_dir[k] as u32 | SUBDIR);
        let ids = of_type(ty);
        dir(&mut sec, type_dir[k], ids.len());
        for (j, &i) in ids.iter().enumerate() {
            ent(&mut sec, type_dir[k], j, items[i].id as u32, lang_dir[i] as u32 | SUBDIR);
            dir(&mut sec, lang_dir[i], 1);
            ent(&mut sec, lang_dir[i], 0, 0, entry[i] as u32);
            // IMAGE_RESOURCE_DATA_ENTRY：OffsetToData（再配置で RVA に）、Size、CodePage、Reserved
            put32(&mut sec, entry[i], data_at[i] as u32);
            put32(&mut sec, entry[i] + 4, items[i].data.len() as u32);
            relocs.push(entry[i] as u32);
            sec[data_at[i]..data_at[i] + items[i].data.len()].copy_from_slice(&items[i].data);
        }
    }
    // ADDR32NB（イメージ先頭からの位置）の再配置の種類
    let reloc_type: u16 = match machine {
        0x014C => 7,
        0xAA64 => 2,
        _ => 3,
    };
    let raw_at = 20 + 40;
    let reloc_at = raw_at + size;
    let sym_at = reloc_at + 10 * relocs.len();
    let mut o = Vec::new();
    // ファイルヘッダ
    o.extend_from_slice(&machine.to_le_bytes());
    o.extend_from_slice(&1u16.to_le_bytes()); // セクション数
    o.extend_from_slice(&0u32.to_le_bytes()); // 日時
    o.extend_from_slice(&(sym_at as u32).to_le_bytes());
    o.extend_from_slice(&2u32.to_le_bytes()); // シンボル数（.rsrc と補助レコード）
    o.extend_from_slice(&0u16.to_le_bytes()); // オプションヘッダ無し
    o.extend_from_slice(&0u16.to_le_bytes());
    // セクションヘッダ
    o.extend_from_slice(b".rsrc\0\0\0");
    o.extend_from_slice(&0u32.to_le_bytes());
    o.extend_from_slice(&0u32.to_le_bytes());
    o.extend_from_slice(&(size as u32).to_le_bytes());
    o.extend_from_slice(&(raw_at as u32).to_le_bytes());
    o.extend_from_slice(&(reloc_at as u32).to_le_bytes());
    o.extend_from_slice(&0u32.to_le_bytes());
    o.extend_from_slice(&(relocs.len() as u16).to_le_bytes());
    o.extend_from_slice(&0u16.to_le_bytes());
    // 初期化済みデータ・読み取り・8 バイト境界
    o.extend_from_slice(&0x4040_0040u32.to_le_bytes());
    o.extend_from_slice(&sec);
    for r in &relocs {
        o.extend_from_slice(&r.to_le_bytes());
        o.extend_from_slice(&0u32.to_le_bytes()); // シンボル 0（.rsrc）
        o.extend_from_slice(&reloc_type.to_le_bytes());
    }
    // シンボル：.rsrc（静的、セクション 1）と、セクションの補助レコード
    o.extend_from_slice(b".rsrc\0\0\0");
    o.extend_from_slice(&0u32.to_le_bytes());
    o.extend_from_slice(&1i16.to_le_bytes());
    o.extend_from_slice(&0u16.to_le_bytes());
    o.push(3); // IMAGE_SYM_CLASS_STATIC
    o.push(1); // 補助レコード 1 つ
    o.extend_from_slice(&(size as u32).to_le_bytes());
    o.extend_from_slice(&(relocs.len() as u16).to_le_bytes());
    o.extend_from_slice(&[0u8; 12]);
    // 文字列テーブル（空）
    o.extend_from_slice(&4u32.to_le_bytes());
    o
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
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}