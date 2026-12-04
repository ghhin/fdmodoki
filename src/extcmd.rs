//! 外部コマンド（Alt のメニュー）の $ オプションの展開と、実行するプログラムの決定。
//! オプションの意味は WinFD と同じ：
//!   $C 名前 / $F フルパス / $X 拡張子なしの名前 / $D ドライブ / $P ディレクトリ
//!   $T マークしたもの（10 個まで） / $TA 10 個ずつ最後まで何回か / $M 1 つずつ（$XT $XTA $XM は拡張子なし）
//!   $R 追加の入力を求めない / $K 起動後に自分を前に出す。英小文字なら 8.3 形式の名前

use std::path::{Path, PathBuf};

use crate::fsutil::{self, disp_path};

/// $T で一度に渡す数
const PER_RUN: usize = 10;

#[derive(Clone)]
pub struct Item {
    pub name: String,
    pub is_dir: bool,
}

/// 展開に使う今の状態
pub struct Ctx {
    pub cwd: PathBuf,
    /// カーソル位置（"." ".." もそのまま）
    pub cur: Option<Item>,
    /// マークしたもの（無ければカーソル位置。"." ".." は入れない）
    pub targets: Vec<Item>,
}

#[derive(Debug, PartialEq)]
pub struct Run {
    pub prog: String,
    pub args: String,
}

#[derive(Debug)]
pub struct Plan {
    pub runs: Vec<Run>,
    /// $K：起動後に自分を前に出す
    pub keep: bool,
    /// $T で渡しきれなかった数
    pub dropped: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Opt {
    Cur,
    Full,
    Stem,
    Drive,
    Dir,
    /// マークしたもの。true なら拡張子なし
    Marks(Group, bool),
    NoAsk,
    Keep,
}

/// マークしたものの渡し方
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Group {
    First,
    All,
    Each,
}

enum Part<'a> {
    Text(&'a str),
    Opt(Opt, bool),
}

/// `$` の後ろの文字列からオプションを読む（オプション, 8.3 形式か, 使った長さ）
fn read_opt(s: &str) -> Option<(Opt, bool, usize)> {
    let b = s.as_bytes();
    let short = b.first()?.is_ascii_lowercase();
    // 2 文字目以降は、1 文字目と大文字・小文字がそろっているときだけオプションの続き
    let at = |i: usize, c: u8| b.get(i) == Some(&if short { c.to_ascii_lowercase() } else { c });
    let (o, n) = match b[0].to_ascii_uppercase() {
        b'C' => (Opt::Cur, 1),
        b'F' => (Opt::Full, 1),
        b'D' => (Opt::Drive, 1),
        b'P' => (Opt::Dir, 1),
        b'R' => (Opt::NoAsk, 1),
        b'K' => (Opt::Keep, 1),
        b'M' => (Opt::Marks(Group::Each, false), 1),
        b'T' if at(1, b'A') => (Opt::Marks(Group::All, false), 2),
        b'T' => (Opt::Marks(Group::First, false), 1),
        b'X' if at(1, b'T') && at(2, b'A') => (Opt::Marks(Group::All, true), 3),
        b'X' if at(1, b'T') => (Opt::Marks(Group::First, true), 2),
        b'X' if at(1, b'M') => (Opt::Marks(Group::Each, true), 2),
        b'X' => (Opt::Stem, 1),
        _ => return None,
    };
    Some((o, short, n))
}

/// 文字列を地の文とオプションに分ける（`$$` は `$`、知らないものはそのまま）
fn parts(s: &str) -> Vec<Part<'_>> {
    let mut v = Vec::new();
    let mut from = 0;
    let mut i = 0;
    while let Some(d) = s[i..].find('$') {
        let d = i + d;
        if s[d + 1..].starts_with('$') {
            v.push(Part::Text(&s[from..d + 1]));
            from = d + 2;
            i = from;
        } else if let Some((o, short, n)) = read_opt(&s[d + 1..]) {
            v.push(Part::Text(&s[from..d]));
            v.push(Part::Opt(o, short));
            from = d + 1 + n;
            i = from;
        } else {
            i = d + 1;
        }
    }
    v.push(Part::Text(&s[from..]));
    v
}

fn opts(s: &str) -> impl Iterator<Item = Opt> + '_ {
    parts(s).into_iter().filter_map(|p| if let Part::Opt(o, _) = p { Some(o) } else { None })
}

/// 追加の入力を求めるか（$R が無い）
pub fn asks(template: &str) -> bool {
    !opts(template).any(|o| o == Opt::NoAsk)
}

/// ファイルを渡すオプションがあるか
pub fn uses_files(template: &str) -> bool {
    opts(template).any(|o| matches!(o, Opt::Cur | Opt::Full | Opt::Stem | Opt::Marks(..)))
}

/// 空白で区切った語（前の空白, 語）。"…" の中の空白では切らない
fn words(s: &str) -> Vec<(&str, &str)> {
    let mut v = Vec::new();
    let mut rest = s;
    loop {
        let sep = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let (gap, r) = rest.split_at(sep);
        if r.is_empty() {
            return v;
        }
        let mut q = false;
        let end = r
            .find(|c: char| {
                q ^= c == '"';
                !q && matches!(c, ' ' | '\t')
            })
            .unwrap_or(r.len());
        v.push((gap, &r[..end]));
        rest = &r[end..];
    }
}

/// " で囲む必要があるか。空白のほか、バッチファイルに渡したときに区切りや別のコマンドとして読まれる文字も囲む
fn needs_quote(s: &str) -> bool {
    s.contains([' ', '\t', '&', '^', '(', ')', '=', ';', ','])
}

fn quoted(s: &str) -> String {
    // 最後の \ は、後ろの " を打ち消さないように重ねる
    format!("\"{}{}\"", s, if s.ends_with('\\') { "\\" } else { "" })
}

fn stem(name: &str, is_dir: bool) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => &name[..i],
        _ => name,
    }
}

/// 8.3 形式のパス（作られていないドライブでは元の名前のまま）
fn short_path(p: &Path) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let w = fsutil::long_path_w(p);
    let mut buf = vec![0u16; 1024];
    let mut n = unsafe { GetShortPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n > buf.len() {
        buf.resize(n, 0);
        n = unsafe { GetShortPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    }
    let s = if n == 0 || n > buf.len() { disp_path(p) } else { disp_path(Path::new(&String::from_utf16_lossy(&buf[..n]))) };
    s.split('\\').map(|c| if is_83(c) { c.to_ascii_uppercase() } else { c.to_string() }).collect::<Vec<_>>().join("\\")
}

/// そのままで 8.3 形式の名前か（WinFD と同じく大文字で渡す）
fn is_83(c: &str) -> bool {
    let (b, e) = c.rsplit_once('.').unwrap_or((c, ""));
    c.is_ascii() && !c.contains(' ') && !b.contains('.') && (1..=8).contains(&b.len()) && e.len() <= 3
}

impl Ctx {
    fn name_of(&self, it: &Item, short: bool) -> String {
        if !short || it.name == "." || it.name == ".." {
            return it.name.clone();
        }
        let s = short_path(&self.cwd.join(&it.name));
        s.rsplit('\\').next().unwrap_or(&s).to_string()
    }

    fn value(&self, o: Opt, short: bool, file: Option<&Item>) -> Result<String, String> {
        let cur = || self.cur.as_ref().ok_or_else(|| "ファイルが選ばれていません".to_string());
        let dir = |p: &Path| {
            let s = if short { short_path(p) } else { disp_path(p) };
            // ルートディレクトリでも最後に \ を付けない
            s.trim_end_matches('\\').to_string()
        };
        Ok(match o {
            Opt::Cur => self.name_of(cur()?, short),
            Opt::Stem => {
                let c = cur()?;
                stem(&self.name_of(c, short), c.is_dir).to_string()
            }
            Opt::Full => {
                let p = fsutil::normalize(&self.cwd.join(&cur()?.name));
                if short { short_path(&p) } else { disp_path(&p) }
            }
            Opt::Dir => dir(&self.cwd),
            Opt::Drive => dir(self.cwd.ancestors().last().unwrap_or(&self.cwd)),
            Opt::Marks(_, no_ext) => match file {
                Some(f) => {
                    let n = self.name_of(f, short);
                    if no_ext { stem(&n, f.is_dir).to_string() } else { n }
                }
                None => String::new(),
            },
            Opt::NoAsk | Opt::Keep => String::new(),
        })
    }

    /// 語を 1 つ展開する。空白などを含む名前は " で囲む（すでに "…" の中なら重ねない）
    fn word(&self, w: &str, file: Option<&Item>) -> Result<String, String> {
        let has_q = w.contains('"');
        let (mut out, mut in_q, mut wrap) = (String::new(), false, false);
        for p in parts(w) {
            match p {
                Part::Text(t) => {
                    in_q ^= t.matches('"').count() % 2 == 1;
                    out.push_str(t);
                }
                Part::Opt(o, short) => {
                    let v = self.value(o, short, file)?;
                    if needs_quote(&v) && has_q && !in_q {
                        out.push_str(&quoted(&v));
                    } else {
                        wrap |= !has_q && needs_quote(&v);
                        out.push_str(&v);
                    }
                }
            }
        }
        Ok(if wrap { quoted(&out) } else { out })
    }
}

/// 先頭のプログラムと残りの引数に分ける。" で囲んでいない空白入りのパス（C:\Program Files\x\y.exe $F）も、
/// 実際にあるものに合わせて分ける
fn split_program<'a>(t: &'a str, cwd: &Path) -> (&'a str, &'a str) {
    let t = t.trim();
    if let Some(r) = t.strip_prefix('"') {
        let i = r.find('"').unwrap_or(r.len());
        return (&r[..i], r.get(i + 1..).unwrap_or(""));
    }
    let first = t.find([' ', '\t']).unwrap_or(t.len());
    if t[..first].contains(['\\', '/']) {
        let limit = t.find(['$', '"']).unwrap_or(t.len());
        // 長い方から見る（C:\Program.exe のようなものを間違って動かさない）
        let mut ends: Vec<usize> = t.match_indices([' ', '\t']).map(|(i, _)| i).filter(|i| *i <= limit).collect();
        if limit == t.len() {
            ends.push(limit);
        }
        if let Some(&e) = ends.iter().rev().find(|&&e| find_exe(&fsutil::resolve(cwd, &t[..e])).is_some()) {
            return (t[..e].trim_end(), &t[e..]);
        }
    }
    (&t[..first], &t[first..])
}

/// あるものを返す（拡張子を省いた .exe なども）
fn find_exe(p: &Path) -> Option<PathBuf> {
    if p.exists() {
        return Some(p.to_path_buf());
    }
    ["com", "exe", "bat", "cmd"].iter().map(|e| PathBuf::from(format!("{}.{}", p.display(), e))).find(|p| p.is_file())
}

/// 実行するものの場所。名前だけなら PATH から探す（今のディレクトリにある同名のものは動かさない）
fn locate(prog: &str, cwd: &Path) -> String {
    if prog.contains("://") {
        return prog.to_string();
    }
    if prog.contains(['\\', '/', ':']) {
        let p = fsutil::resolve(cwd, prog);
        return disp_path(&find_exe(&p).unwrap_or(p));
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|d| d.is_absolute())
        .find_map(|d| find_exe(&d.join(prog)).filter(|p| p.is_file()))
        .map(|p| disp_path(&p))
        .unwrap_or_else(|| prog.to_string())
}

/// メニューのアイコンを取り出すファイル（分からない・ネットワーク上なら None）
pub fn icon_file(template: &str, cwd: &Path) -> Option<PathBuf> {
    let t = fsutil::expand_env(template);
    // つながらないネットワークを調べて待たされないように、先頭を見て決める
    if t.trim().trim_start_matches('"').starts_with(r"\\") || fsutil::is_remote(Path::new(t.trim().trim_start_matches('"').get(..3)?)) {
        return None;
    }
    let (prog, _) = split_program(&t, cwd);
    if prog.contains('$') {
        return None;
    }
    Some(PathBuf::from(locate(prog, cwd))).filter(|p| p.is_absolute() && p.is_file())
}

/// 登録したコマンドを、実際に実行するもの（$TA・$M なら何回か）にする
pub fn plan(template: &str, ctx: &Ctx) -> Result<Plan, String> {
    let t = fsutil::expand_env(template);
    let mut group = None;
    for o in opts(&t) {
        if let Opt::Marks(g, _) = o {
            if *group.get_or_insert(g) != g {
                return Err("$T・$TA・$M は 1 つのコマンドに混ぜて使えません".into());
            }
        }
    }
    let chunks: Vec<&[Item]> = match group {
        None => vec![&[]],
        Some(_) if ctx.targets.is_empty() => return Err("渡すファイルがありません（. と .. は渡しません）".into()),
        Some(Group::First) => vec![&ctx.targets[..ctx.targets.len().min(PER_RUN)]],
        Some(Group::All) => ctx.targets.chunks(PER_RUN).collect(),
        Some(Group::Each) => ctx.targets.chunks(1).collect(),
    };
    let (prog_t, args_t) = split_program(&t, &ctx.cwd);
    if prog_t.trim().is_empty() {
        return Err("コマンドが空です".into());
    }
    let mut runs = Vec::new();
    for files in chunks {
        let mut prog = String::new();
        for p in parts(prog_t) {
            match p {
                Part::Text(s) => prog.push_str(s),
                Part::Opt(o, short) => prog.push_str(&ctx.value(o, short, files.first())?),
            }
        }
        // $C などで選んだファイルそのものを動かすときは、今のディレクトリのもの
        let prog = if opts(prog_t).next().is_some() {
            disp_path(&fsutil::normalize(&ctx.cwd.join(&prog)))
        } else {
            locate(&prog, &ctx.cwd)
        };
        let mut args = String::new();
        for (gap, w) in words(args_t) {
            let out = if opts(w).any(|o| matches!(o, Opt::Marks(..))) {
                // $XT.doc のような語は、語ごとファイルの数だけ並べる
                files.iter().map(|f| ctx.word(w, Some(f))).collect::<Result<Vec<_>, _>>()?.join(" ")
            } else {
                ctx.word(w, None)?
            };
            // $R・$K だけの語は無くなる
            if !out.is_empty() {
                args.push_str(gap);
                args.push_str(&out);
            }
        }
        runs.push(Run { prog, args: args.trim().to_string() });
    }
    let dropped = if group == Some(Group::First) { ctx.targets.len().saturating_sub(PER_RUN) } else { 0 };
    let keep = opts(&t).any(|o| o == Opt::Keep);
    Ok(Plan { runs, keep, dropped })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(n: &str) -> Item {
        Item { name: n.into(), is_dir: false }
    }
    /// 今のディレクトリ C:\Data 1、カーソル Cursor.txt
    fn ctx(marks: &[&str]) -> Ctx {
        Ctx { cwd: PathBuf::from(r"C:\Data 1"), cur: Some(item("Cursor.txt")), targets: marks.iter().map(|n| item(n)).collect() }
    }
    fn args(t: &str, c: &Ctx) -> Vec<String> {
        plan(&format!(r"C:\nothing\x.exe {}", t), c).unwrap().runs.into_iter().map(|r| r.args).collect()
    }

    /// WinFD の説明にある展開例
    #[test]
    fn winfd_examples() {
        let c = ctx(&["Mark 01.dat", "Mark02.dat"]);
        assert_eq!(args("$C", &c), ["Cursor.txt"]);
        assert_eq!(args("$F", &c), [r#""C:\Data 1\Cursor.txt""#]);
        assert_eq!(args("$T", &c), [r#""Mark 01.dat" Mark02.dat"#]);
        assert_eq!(args(r"$T \abc", &c), [r#""Mark 01.dat" Mark02.dat \abc"#]);
        assert_eq!(args("$M bak", &c), [r#""Mark 01.dat" bak"#, "Mark02.dat bak"]);
        let c = ctx(&["A.TXT", "B.TXT", "C D.txt"]);
        assert_eq!(args(r#"$M "$XM.bak""#, &c), [r#"A.TXT "A.bak""#, r#"B.TXT "B.bak""#, r#""C D.txt" "C D.bak""#]);
        assert_eq!(args("$T $XT.doc", &c), [r#"A.TXT B.TXT "C D.txt" A.doc B.doc "C D.doc""#]);
    }

    #[test]
    fn other_options_and_quotes() {
        let c = ctx(&["a.txt"]);
        assert_eq!(args("$X $D $P", &c), [r#"Cursor C: "C:\Data 1""#]);
        assert_eq!(args(r"$P\$C", &c), [r#""C:\Data 1\Cursor.txt""#]);
        assert_eq!(args(r"$P\", &c), [r#""C:\Data 1\\""#], "最後の \\ で \" を打ち消さない");
        assert_eq!(args(r#""$P\$C" /o:"x y"\$C  z"#, &c), [r#""C:\Data 1\Cursor.txt" /o:"x y"\Cursor.txt  z"#]);
        assert_eq!(args("$T $R $K", &c), ["a.txt"], "$R $K は渡さない");
        assert_eq!(args("$$T $Z 5$", &c), ["$T $Z 5$"], "$$ は $、知らないものはそのまま");
        let root = Ctx { cwd: PathBuf::from(r"C:\"), cur: Some(item("x.txt")), targets: vec![] };
        assert_eq!(args("$P $D $F", &root), [r"C: C: C:\x.txt"]);
        // バッチファイルに渡しても別のコマンドにならない
        assert_eq!(args("$T", &ctx(&["a&calc.txt", "b,c.txt"])), [r#""a&calc.txt" "b,c.txt""#]);
        // "." ".." はマークの代わりにしない
        let dot = Ctx { cwd: PathBuf::from(r"C:\w"), cur: Some(Item { name: "..".into(), is_dir: true }), targets: vec![] };
        assert!(plan("x $T", &dot).is_err() && plan("x $M", &dot).is_err());
        assert_eq!(args("$F", &dot), [r"C:\"]);
        assert!(plan("x $T $M", &c).is_err() && plan("x $XTA $T", &c).is_err(), "混ぜられない");
        assert!(plan("  ", &c).is_err());
        assert!(asks("x $T") && !asks("x $T $R") && !asks("x $r") && asks("x $$R"));
        assert!(uses_files("x $XM") && !uses_files("x $P $D $R"));
        assert!(plan("x $K", &c).unwrap().keep && !plan("x", &c).unwrap().keep);
    }

    #[test]
    fn ten_at_a_time() {
        let names: Vec<String> = (0..23).map(|i| format!("f{}", i)).collect();
        let c = ctx(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let p = plan("x $T", &c).unwrap();
        assert_eq!((p.runs.len(), p.dropped), (1, 13));
        assert_eq!(p.runs[0].args, names[..10].join(" "));
        let p = plan("x $TA", &c).unwrap();
        assert_eq!((p.runs.len(), p.dropped), (3, 0));
        assert_eq!(p.runs[2].args, names[20..].join(" "));
        assert_eq!(plan("x $M", &c).unwrap().runs.len(), 23);
    }

    #[test]
    fn program_path_with_spaces() {
        let d = std::env::temp_dir().join(format!("fdmodoki ext {}", std::process::id()));
        std::fs::create_dir_all(d.join("my tool")).unwrap();
        let exe = d.join("my tool").join("run it.bat");
        std::fs::write(&exe, "").unwrap();
        let e = disp_path(&exe);
        let c = ctx(&["a.txt"]);
        let one = |t: String| {
            let r = plan(&t, &c).unwrap().runs.remove(0);
            (r.prog, r.args)
        };
        // " が無くても、あっても、拡張子が無くても同じもの
        for t in [format!("{} $T -x", e), format!("\"{}\" $T -x", e), format!("{} $T -x", e.trim_end_matches(".bat"))] {
            assert_eq!(one(t), (e.clone(), "a.txt -x".into()));
        }
        assert_eq!(one(format!("{} -a b", e)), (e.clone(), "-a b".into()));
        assert_eq!(one(e.clone()), (e.clone(), String::new()));
        assert_eq!(icon_file(&format!("{} $T", e), &c.cwd), Some(exe));
        assert_eq!(icon_file(r"\\no-such-server\x\y.exe $T", &c.cwd), None);
        // 名前だけなら PATH から。今のディレクトリの同名のものは使わない
        std::fs::write(d.join("cmd.exe"), "").unwrap();
        let here = Ctx { cwd: d.clone(), cur: Some(item("run.bat")), targets: vec![] };
        let r = plan("cmd /c dir", &here).unwrap().runs.remove(0);
        assert!(r.prog.to_lowercase().ends_with(r"\system32\cmd.exe"), "{}", r.prog);
        assert_eq!(r.args, "/c dir");
        // 選んだファイルそのものを動かす
        assert_eq!(plan("$C /s", &here).unwrap().runs[0], Run { prog: disp_path(&d.join("run.bat")), args: "/s".into() });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn short_names() {
        assert!(is_83("Mark02.dat") && is_83("MARK01~1.DAT") && !is_83("Mark 01.dat") && !is_83("a.b.c") && !is_83("longname1.txt") && !is_83("日本.txt"));
        let d = std::env::temp_dir().join(format!("fdm{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("Cursor.txt"), "").unwrap();
        std::fs::write(d.join("long file name.text"), "").unwrap();
        let c = Ctx { cwd: d.clone(), cur: Some(item("Cursor.txt")), targets: vec![item("long file name.text")] };
        assert_eq!(args("$c $x", &c), ["CURSOR.TXT CURSOR"]);
        // 8.3 形式の名前を作らないドライブでは長い名前のまま " で囲む
        let a = args("$t", &c).remove(0);
        let name = a.trim_matches('"');
        assert!(d.join(name).is_file(), "{}", a);
        assert!(!a.contains(' ') || a.starts_with('"'), "{}", a);
        let f = args("$f", &c).remove(0);
        assert!(Path::new(f.trim_matches('"')).is_file() && f.trim_matches('"').ends_with(r"\CURSOR.TXT"), "{}", f);
        let _ = std::fs::remove_dir_all(&d);
    }
}
