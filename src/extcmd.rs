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

    /// 引数全体を展開する（$R・$K だけの語は無くなる）
    fn expand(&self, t: &str, files: &[Item], shell: Shell) -> Result<String, String> {
        let mut args = String::new();
        for (gap, w) in words(t) {
            let out = if opts(w).any(|o| matches!(o, Opt::Marks(..))) {
                // $XT.doc のような語は、語ごとファイルの数だけ並べる
                files.iter().map(|f| self.word(w, Some(f), shell)).collect::<Result<Vec<_>, _>>()?.join(" ")
            } else {
                self.word(w, None, shell)?
            };
            if !out.is_empty() {
                args.push_str(gap);
                args.push_str(&out);
            }
        }
        Ok(args.trim().to_string())
    }

    /// 渡す名前に、この文字のどれかを含むものがあれば返す
    fn find_char(&self, t: &str, files: &[Item], chars: &[char]) -> Result<Option<String>, String> {
        for p in parts(t) {
            if let Part::Opt(o, short) = p {
                let files: Vec<Option<&Item>> = if matches!(o, Opt::Marks(..)) { files.iter().map(Some).collect() } else { vec![None] };
                for f in files {
                    let v = self.value(o, short, f)?;
                    if v.contains(chars) {
                        return Ok(Some(v));
                    }
                }
            }
        }
        Ok(None)
    }

    /// cmd.exe の引数。/c の後ろは cmd が外側の " を外してから読むので、外した後に名前が " で囲まれているようにする
    fn cmd_args(&self, t: &str, files: &[Item]) -> Result<String, String> {
        let low = t.to_ascii_lowercase();
        let Some(i) = ["/c", "/k", "/r"].iter().filter_map(|s| low.find(s)).min() else {
            return self.expand(t, files, Shell::Cmd);
        };
        let body = &t[i + 2..];
        if self.expand(body, files, Shell::Cmd)?.is_empty() {
            return self.expand(t, files, Shell::Cmd);
        }
        if delayed_expansion(&low[..i]) {
            if let Some(v) = self.find_char(body, files, &['!'])? {
                return Err(format!("遅延展開（/v:on など）が有効な cmd には、! を含む名前を安全に渡せません: {}", v));
            }
        }
        if rereads(body) {
            if let Some(v) = self.find_char(body, files, &['%', '!', '^', '&'])? {
                return Err(format!("call・start・cmd を使うコマンドには、% ! ^ & を含む名前を安全に渡せません: {}", v));
            }
        }
        // | の両側は cmd が別の cmd で動かすので、% がもう一度展開される
        if body.replace("||", "").contains('|') {
            if let Some(v) = self.find_char(body, files, &['%'])? {
                return Err(format!("| を使うコマンドには、% を含む名前を安全に渡せません: {}", v));
            }
        }
        let inner = self.expand(&self.cmd_command(body, files.first())?, files, Shell::Cmd)?;
        // /s は「必ず外側の " だけを外す」
        Ok(format!("{} /s {} \"{}\"", self.expand(&t[..i], files, Shell::Cmd)?, &t[i..i + 2], inner).trim_start().to_string())
    }

    /// cmd /c の後ろのコマンドを、外側の " を付ける前の形にする。
    /// コマンドを囲む " は外し（"type $F" >out.txt のように後ろに続きがあっても）、実行ファイルの名前は " で囲む。
    /// 実行ファイルが見つからなければエラーにする（cmd に任せると、途中の空白で切った名前や、今のディレクトリの同名のものが動く）
    fn cmd_command(&self, body: &str, file: Option<&Item>) -> Result<String, String> {
        let b = body.trim();
        let Some(quoted) = b.strip_prefix('"') else { return self.cmd_first(b, file) };
        let seg_t = quoted.split('"').next().unwrap_or("");
        let seg = self.raw(seg_t, file)?;
        let path = starts_with_path(&seg);
        if !seg.is_empty() && (path || opts(seg_t).next().is_some()) && find_program(&self.cwd.join(&seg)).is_some() {
            return Ok(b.to_string());
        }
        let s = strip_command_quotes(b);
        if path {
            // "C:\my tool\x.exe $F" のように引数まで囲んだもの。実行ファイルの名前だけを囲み直す
            let (p, rest) = split_program(&s, &self.cwd, true).map_err(|_| not_found(&seg))?;
            return Ok(format!("\"{}\"{}", p, rest));
        }
        self.cmd_first(&s, file)
    }

    /// 最初に動くコマンドを確かめ、実行ファイルなら " で囲んだパスにする
    fn cmd_first(&self, body: &str, file: Option<&Item>) -> Result<String, String> {
        let b = body.trim();
        // ( や @、前に書いたリダイレクト（>out.txt x.exe）の後ろがコマンド
        let lead = leading(b);
        if lead > 0 {
            return Ok(format!("{} {}", &b[..lead], self.cmd_first(&b[lead..], file)?));
        }
        let first = b.split([' ', '\t']).next().unwrap_or("");
        if first.eq_ignore_ascii_case("call") {
            return Ok(format!("{} {}", first, self.cmd_first(&b[first.len()..], file)?));
        }
        if first.eq_ignore_ascii_case("start") {
            return self.cmd_start(b, first.len(), file);
        }
        if let Some(q) = b.strip_prefix('"') {
            let seg_t = q.split('"').next().unwrap_or("");
            let seg = self.raw(seg_t, file)?;
            if starts_with_path(&seg) || opts(seg_t).next().is_some() {
                return if find_exe(&self.cwd.join(&seg)).is_some() { Ok(b.to_string()) } else { Err(not_found(&seg)) };
            }
            let exists = |p: &String| !seg.is_empty() && (p.contains("://") || find_exe(Path::new(p)).is_some());
            let p = locate(&seg, &self.cwd).filter(exists).ok_or_else(|| not_found(&seg))?;
            return Ok(format!("\"{}\"{}", p.replace('$', "$$"), q.get(seg_t.len() + 1..).unwrap_or("")));
        }
        if starts_with_path(b) && !(first.len() == 2 && first.ends_with(':')) {
            let (head, tail) = b.split_at(command_end(b));
            let (p, rest) = split_program(head, &self.cwd, false)?;
            let raw = self.raw(p, file)?;
            find_exe(&self.cwd.join(&raw)).ok_or_else(|| not_found(&raw))?;
            let gap = if head.ends_with([' ', '\t']) { " " } else { "" };
            return Ok(format!("\"{}\"{}{}{}", p, rest, gap, tail));
        }
        let end = b.find(|c: char| c.is_whitespace() || "<>&|()\"$/,;=".contains(c)).unwrap_or(b.len());
        let name = &b[..end];
        let low = name.to_ascii_lowercase();
        if name.is_empty() || name.contains(['\\', ':']) || BUILTIN.contains(&low.trim_end_matches('.')) || low.starts_with("echo.") {
            return Ok(b.to_string());
        }
        // 名前だけのものは PATH から（cmd は今のディレクトリを先に探してしまう）
        let p = locate(name, &self.cwd).ok_or_else(|| not_found(name))?;
        Ok(format!("\"{}\"{}", p.replace('$', "$$"), &b[end..]))
    }

    /// start ["題名"] [/オプション] コマンド
    fn cmd_start(&self, b: &str, mut at: usize, file: Option<&Item>) -> Result<String, String> {
        let (mut titled, mut dir, mut moved) = (false, false, false);
        for (gap, w) in words(&b[at..]) {
            let title = !titled && !dir && w.starts_with('"');
            if !(title || dir || w.starts_with('/')) {
                break;
            }
            titled |= title;
            dir = !dir && w.eq_ignore_ascii_case("/d");
            moved |= w.to_ascii_lowercase().starts_with("/d");
            at += gap.len() + w.len();
        }
        let (head, rest) = b.split_at(at);
        // アドレスは関連付けで開く
        if rest.trim().is_empty() || rest.split_whitespace().next().is_some_and(|w| w.contains("://")) {
            return Ok(b.to_string());
        }
        let mut cmd = self.cmd_first(rest, file)?;
        // 題名が無いと、" で囲んだ実行ファイルの名前が題名として読まれる
        let title = if titled { "" } else { " \"\"" };
        // start はバッチファイルを cmd /k "x.bat" "a b.txt" の形で動かし、そこで外側の " が外れて途中の空白で切れる。
        // call を付けると " で始まらないので外れない
        let (gap, word) = words(&cmd).first().map_or((0, ""), |w| (w.0.len(), w.1));
        let prog = find_program(&self.cwd.join(self.raw(&word.replace('"', ""), file)?));
        // /d で移った先の同名のものではなく、確かめたものを動かす
        if let (true, Some(p)) = (moved, &prog) {
            cmd = format!("\"{}\"{}", disp_path(p).replace('$', "$$"), &cmd[gap + word.len()..]);
        }
        let call = if prog.is_some_and(|p| shell_of(&disp_path(&p)) == Shell::Batch) { "call " } else { "" };
        Ok(format!("{}{}{} {}{}", &head[..5], title, &head[5..], call, cmd))
    }
    /// " を付けずに展開する
    fn raw(&self, t: &str, file: Option<&Item>) -> Result<String, String> {
        let mut s = String::new();
        for p in parts(t) {
            match p {
                Part::Text(t) => s.push_str(t),
                Part::Opt(o, short) => s.push_str(&self.value(o, short, file)?),
            }
        }
        Ok(s)
    }

    /// 語を 1 つ展開する。空白などを含む名前は " で囲む（すでに "…" の中なら重ねない）。
    /// cmd.exe を通るなら、名前の中の %…% を cmd が環境変数として展開しないようにする（" で囲んでも展開される）
    fn word(&self, w: &str, file: Option<&Item>, shell: Shell) -> Result<String, String> {
        let has_q = w.contains('"');
        let (mut out, mut in_q, mut wrap) = (String::new(), false, false);
        for p in parts(w) {
            match p {
                Part::Text(t) => {
                    in_q ^= t.matches('"').count() % 2 == 1;
                    out.push_str(t);
                }
                Part::Opt(o, short) => {
                    let mut v = self.value(o, short, file)?;
                    let quote = needs_quote(&v);
                    if shell != Shell::None {
                        // %cd:~,% は空になるので、前の % だけが残る
                        v = v.replace('%', "%%cd:~,%");
                    }
                    // cmd では >$F のような書き方もあるので、語全体ではなく名前だけを囲む
                    if quote && !in_q && (has_q || shell == Shell::Cmd) {
                        out.push_str(&quoted(&v));
                    } else {
                        wrap |= !has_q && quote;
                        out.push_str(&v);
                    }
                }
            }
        }
        Ok(if wrap { quoted(&out) } else { out })
    }
}

const EXE_EXT: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

fn has_exe_ext(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    EXE_EXT.iter().any(|e| low.ends_with(e))
}

/// 空白の後ろも、前から続くパスのように見えるか（.\my tool\x.cmd の「 tool\x.cmd」）
fn continues_path(rest: &str) -> bool {
    rest.split_whitespace()
        .take_while(|w| !w.starts_with(['-', '/']) && !w.starts_with(r"\\") && w.get(1..2) != Some(":"))
        .any(|w| w.contains('\\') || has_exe_ext(w))
}

fn not_found(prog: &str) -> String {
    format!("{} が見つかりません（場所と拡張子を確かめて下さい。空白を含むパスは \" で囲めます）", prog.trim())
}

/// 先頭のプログラムと残りの引数に分ける。" で囲んでいない空白入りのパス（C:\Program Files\x\y.exe $F）も、
/// 実際にあるものに合わせて分ける。.\my tool\x.cmd が無いときに .\my.cmd を動かすような分け方はしない。
/// strict なら、拡張子まで書いた実行ファイルだけを認める
fn split_program<'a>(t: &'a str, cwd: &Path, strict: bool) -> Result<(&'a str, &'a str), String> {
    let t = t.trim();
    if let Some(r) = t.strip_prefix('"') {
        let i = r.find('"').unwrap_or(r.len());
        return Ok((&r[..i], r.get(i + 1..).unwrap_or("")));
    }
    let first = t.find([' ', '\t']).unwrap_or(t.len());
    if t[..first].contains(['\\', '/']) {
        let limit = t.find(['$', '"']).unwrap_or(t.len());
        // 長い方から見る（C:\Program.exe のようなものを間違って動かさない）
        let mut ends: Vec<usize> = t.match_indices([' ', '\t']).map(|(i, _)| i).filter(|i| *i <= limit).collect();
        if limit == t.len() {
            ends.push(limit);
        }
        let found = ends.iter().rev().find(|&&e| {
            let p = fsutil::resolve(cwd, &t[..e]);
            let exact = is_program(&p) && if strict { has_exe_ext(&t[..e]) } else { p.extension().is_some() };
            exact || (!strict && find_exe(&p).is_some() && !continues_path(&t[e..limit]))
        });
        if let Some(&e) = found {
            return Ok((t[..e].trim_end(), &t[e..]));
        }
        let until = t[first..].find(['$', '"']).map_or(t.len(), |i| first + i);
        if continues_path(&t[first..until]) && !(limit < first && has_exe_ext(&t[..first])) {
            return Err(not_found(&t[..until]));
        }
    }
    if strict {
        return Err(not_found(t));
    }
    Ok((&t[..first], &t[first..]))
}

/// ファイルか（ストアのアプリの別名はたどれないが、実行はできる）
fn is_program(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) => m.is_file(),
        Err(_) => std::fs::symlink_metadata(p).is_ok(),
    }
}

/// 実行できるファイル。拡張子を省いた .exe なども（拡張子が無ければそちらを先に見る。npm と npm.cmd が並んでいるなど）
fn find_program(p: &Path) -> Option<PathBuf> {
    let with_ext = || ["com", "exe", "bat", "cmd"].iter().map(|e| PathBuf::from(format!("{}.{}", p.display(), e))).find(|p| is_program(p));
    let itself = || is_program(p).then(|| p.to_path_buf());
    if p.extension().is_some() { itself().or_else(with_ext) } else { with_ext().or_else(itself) }
}

/// find_program と同じだが、ディレクトリ（エクスプローラで開く）でもよい
fn find_exe(p: &Path) -> Option<PathBuf> {
    find_program(p).or_else(|| p.is_dir().then(|| p.to_path_buf()))
}

/// レジストリの App Paths に登録されたプログラム（chrome など）
fn app_path(prog: &str) -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let exe = if Path::new(prog).extension().is_some() { prog.to_string() } else { format!("{}.exe", prog) };
    let key = fsutil::wz(&format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{}", exe));
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().find_map(|root| {
        let mut buf = [0u16; 1024];
        let mut size = std::mem::size_of_val(&buf) as u32;
        let r = unsafe { RegGetValueW(root, key.as_ptr(), std::ptr::null(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut size) };
        if r != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let p = PathBuf::from(String::from_utf16_lossy(&buf[..n]).trim().trim_matches('"'));
        (p.is_absolute() && is_program(&p)).then_some(p)
    })
}

/// 実行するものの場所。名前だけなら PATH と App Paths から探す。無ければ None
/// （名前だけを ShellExecute に渡すと、今のディレクトリにある同名のものが動いてしまう）
fn locate(prog: &str, cwd: &Path) -> Option<String> {
    if prog.contains("://") {
        return Some(prog.to_string());
    }
    if prog.contains(['\\', '/', ':']) {
        let p = fsutil::resolve(cwd, prog);
        return Some(disp_path(&find_exe(&p).unwrap_or(p)));
    }
    on_path(prog).or_else(|| app_path(prog)).map(|p| disp_path(&p))
}

/// PATH にあるプログラム
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").iter().flat_map(std::env::split_paths).filter(|d| d.is_absolute()).find_map(|d| find_program(&d.join(name)))
}

/// cmd.exe の中にあるコマンド
const BUILTIN: &[&str] = &[
    "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir", "echo", "endlocal", "erase", "exit", "for", "ftype",
    "goto", "if", "md", "mkdir", "mklink", "move", "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename", "rmdir", "set",
    "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol",
];

/// cmd のコマンドがパスで始まるか（cd\ や dir\ のような書き方と、<C:\x のようなリダイレクトは除く）
fn starts_with_path(s: &str) -> bool {
    let w = s.split_whitespace().next().unwrap_or("");
    let n = w.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(w.len());
    let builtin = BUILTIN.contains(&w[..n].to_ascii_lowercase().as_str());
    !builtin && !w.starts_with(['<', '>']) && (w.contains('\\') || w.starts_with(['.', '/']) || w.get(1..2) == Some(":"))
}

/// cmd.exe が引数を読むときの読み方
#[derive(Clone, Copy, PartialEq)]
enum Shell {
    /// cmd.exe を通らない
    None,
    /// バッチファイル
    Batch,
    /// cmd.exe そのもの
    Cmd,
}

fn shell_of(prog: &str) -> Shell {
    let p = prog.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    if p.ends_with(".bat") || p.ends_with(".cmd") {
        Shell::Batch
    } else if p.ends_with(r"\cmd.exe") {
        Shell::Cmd
    } else {
        Shell::None
    }
}

/// cmd が !…! も展開するか（遅延展開）。switches は /c より前の部分（小文字）で、/v が無ければレジストリの設定
fn delayed_expansion(switches: &str) -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    if let Some(i) = switches.rfind("/v") {
        return !switches[i + 2..].starts_with(":off");
    }
    let (key, name) = (fsutil::wz(r"Software\Microsoft\Command Processor"), fsutil::wz("DelayedExpansion"));
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .find_map(|root| {
            let (mut v, mut size) = (0u32, 4u32);
            let p = &mut v as *mut u32 as *mut _;
            let r = unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), p, &mut size) };
            (r == 0).then_some(v == 1)
        })
        .unwrap_or(false)
}

/// コマンドを囲む " を外す。後ろの " がほかの名前のもの（"type $F" >"out 1.txt"）でなければ、cmd と同じく最初と最後の " になる
fn strip_command_quotes(b: &str) -> String {
    let mut q = false;
    let end = b
        .find(|c: char| {
            q ^= c == '"';
            !q && matches!(c, ' ' | '\t' | '<' | '>' | '&' | '|')
        })
        .unwrap_or(b.len());
    let last = if end > 1 && b[..end].ends_with('"') { end - 1 } else { b.rfind('"').unwrap_or(0) };
    if last == 0 {
        return b[1..].to_string();
    }
    format!("{}{}", &b[1..last], &b[last + 1..])
}

/// コマンドの前に書ける ( と @ とリダイレクト（>out.txt、2>&1 など）の長さ。無ければ 0
fn leading(b: &str) -> usize {
    if b.starts_with(['(', '@']) {
        return 1;
    }
    let r = b.trim_start_matches(|c: char| c.is_ascii_digit());
    if !r.starts_with(['<', '>']) || b.len() - r.len() > 1 {
        return 0;
    }
    let r = r.trim_start_matches(['<', '>']).trim_start();
    if let Some(n) = r.strip_prefix('&') {
        return b.len() - n.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    }
    b.len() - r.len() + command_word_end(r, true)
}

/// 1 つ目のコマンドの終わり（" の外の & | < > と、対応する ( の無い )）
fn command_end(b: &str) -> usize {
    command_word_end(b, false)
}

fn command_word_end(b: &str, word: bool) -> usize {
    let (mut q, mut depth) = (false, 0);
    b.find(|c: char| {
        q ^= c == '"';
        if q {
            return false;
        }
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return true,
            ')' => depth -= 1,
            _ => {}
        }
        matches!(c, '&' | '|' | '<' | '>') || (word && matches!(c, ' ' | '\t'))
    })
    .unwrap_or(b.len())
}

/// コマンドの中でもう一度 cmd に読ませるもの（名前の特別な文字が、そこでまた解釈される）
fn rereads(body: &str) -> bool {
    body.to_ascii_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .any(|w| matches!(w, "call" | "start" | "cmd" | "cmd.exe"))
}

/// メニューのアイコンを取り出すファイル（分からない・ネットワーク上なら None）
pub fn icon_file(template: &str, cwd: &Path) -> Option<PathBuf> {
    let t = fsutil::expand_env(template);
    // つながらないネットワークを調べて待たされないように、先頭を見て決める
    if t.trim().trim_start_matches('"').starts_with(r"\\") || fsutil::is_remote(Path::new(t.trim().trim_start_matches('"').get(..3)?)) {
        return None;
    }
    let (prog, _) = split_program(&t, cwd, false).ok()?;
    if prog.contains('$') {
        return None;
    }
    locate(prog, cwd).map(PathBuf::from).filter(|p| p.is_absolute() && p.is_file())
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
    let (prog_t, args_t) = split_program(&t, &ctx.cwd, false)?;
    if prog_t.trim().is_empty() {
        return Err("コマンドが空です".into());
    }
    let mut runs = Vec::new();
    for files in chunks {
        let prog = ctx.raw(prog_t, files.first())?;
        // $C などで選んだファイルそのものを動かすときは、今のディレクトリのもの
        let prog = if opts(prog_t).next().is_some() {
            disp_path(&fsutil::normalize(&ctx.cwd.join(&prog)))
        } else {
            locate(&prog, &ctx.cwd).ok_or_else(|| format!("{} が見つかりません（PATH に無いものはフルパスで登録して下さい）", prog))?
        };
        let shell = shell_of(&prog);
        if shell == Shell::Batch && prog.matches('%').count() > 1 {
            return Err(format!("パスに % を含むバッチファイルは安全に実行できません: {}", prog));
        }
        if shell == Shell::Batch && delayed_expansion("") {
            if let Some(v) = ctx.find_char(args_t, files, &['!'])? {
                return Err(format!("遅延展開が有効な設定（レジストリ）なので、! を含む名前をバッチファイルに安全に渡せません: {}", v));
            }
        }
        let args = if shell == Shell::Cmd { ctx.cmd_args(args_t, files)? } else { ctx.expand(args_t, files, shell)? };
        runs.push(Run { prog, args });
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
        assert!(plan(r"C:\x $T", &dot).is_err() && plan(r"C:\x $M", &dot).is_err());
        assert_eq!(args("$F", &dot), [r"C:\"]);
        assert!(plan(r"C:\x $T $M", &c).is_err() && plan(r"C:\x $XTA $T", &c).is_err(), "混ぜられない");
        assert!(plan("  ", &c).is_err());
        assert!(asks("x $T") && !asks("x $T $R") && !asks("x $r") && asks("x $$R"));
        assert!(uses_files("x $XM") && !uses_files("x $P $D $R"));
        assert!(plan(r"C:\x $K", &c).unwrap().keep && !plan(r"C:\x", &c).unwrap().keep);
    }

    #[test]
    fn ten_at_a_time() {
        let names: Vec<String> = (0..23).map(|i| format!("f{}", i)).collect();
        let c = ctx(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let p = plan(r"C:\x $T", &c).unwrap();
        assert_eq!((p.runs.len(), p.dropped), (1, 13));
        assert_eq!(p.runs[0].args, names[..10].join(" "));
        let p = plan(r"C:\x $TA", &c).unwrap();
        assert_eq!((p.runs.len(), p.dropped), (3, 0));
        assert_eq!(p.runs[2].args, names[20..].join(" "));
        assert_eq!(plan(r"C:\x $M", &c).unwrap().runs.len(), 23);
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
        assert_eq!(r.args, r#"/s /c "dir""#);
        // 選んだファイルそのものを動かす
        assert_eq!(plan("$C /s", &here).unwrap().runs[0], Run { prog: disp_path(&d.join("run.bat")), args: "/s".into() });
        let _ = std::fs::remove_dir_all(&d);
    }

    /// PATH に無い名前は、今のディレクトリに同名のものがあっても動かさずエラーにする
    #[test]
    fn unknown_name_is_an_error() {
        let d = std::env::temp_dir().join(format!("fdmodoki_unk{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("fdmodoki-no-such.bat"), "").unwrap();
        std::fs::write(d.join("tool"), "").unwrap();
        std::fs::write(d.join("tool.cmd"), "").unwrap();
        let c = Ctx { cwd: d.clone(), cur: Some(item("a.txt")), targets: vec![] };
        for t in ["fdmodoki-no-such $C", "fdmodoki-no-such.bat $C", "\"fdmodoki-no-such\""] {
            assert!(plan(t, &c).unwrap_err().contains("見つかりません"), "{}", t);
            assert_eq!(icon_file(t, &c.cwd), None);
        }
        // 場所を書けば、今のディレクトリのものも動かせる。拡張子を省いたら .cmd などを先に
        assert_eq!(plan(r".\fdmodoki-no-such $C", &c).unwrap().runs[0].prog, disp_path(&d.join("fdmodoki-no-such.bat")));
        assert_eq!(plan(r".\tool", &c).unwrap().runs[0].prog, disp_path(&d.join("tool.cmd")));
        // アドレスはそのまま
        assert_eq!(plan("https://example.com/ $R", &c).unwrap().runs[0].prog, "https://example.com/");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 登録したものが無いとき、途中の空白で切った名前のもの（my.cmd）や、今のディレクトリの同名のものを動かさない
    #[test]
    fn missing_program_does_not_run_another() {
        let d = std::env::temp_dir().join(format!("fdmodoki_miss{}", std::process::id()));
        std::fs::create_dir_all(d.join("my tool")).unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        for n in ["my.cmd", r"sub\my.cmd", "fdmodoki-no-such.cmd", r"my tool\run.cmd", "findstr.cmd"] {
            std::fs::write(d.join(n), "").unwrap();
        }
        let c = Ctx { cwd: d.clone(), cur: Some(item("a.txt")), targets: vec![item("a.txt")] };
        let abs = disp_path(&d);
        for p in [r".\my tool\missing.cmd", r".\my tool.cmd", r"sub\my tool\missing.cmd", r"sub/my tool/missing.cmd"] {
            for p in [p.to_string(), format!(r"{}\{}", abs, p.trim_start_matches(r".\"))] {
                for t in [
                    format!("cmd /d /c \"{}\" $C $R", p),
                    format!("cmd /d /c \"{}\" $R", p),
                    format!("cmd /d /c \"{}\" >out.txt $R", p),
                    format!("cmd /d /c \"{} $C\" $R", p),
                    format!("cmd /d /c \"\"{}\" \"$C\"\" $R", p),
                    format!("cmd /d /c {} $C $R", p),
                    format!("cmd /d /c {} $R", p),
                    format!("cmd /d /c {}>out.txt $R", p),
                    format!("cmd /d /c {} & echo $C $R", p),
                    format!("cmd /d /c @{} $C $R", p),
                    format!("cmd /d /c ({} $C) $R", p),
                    format!("cmd /d /c ({}) $R", p),
                    format!("cmd /d /c >\"o 1.txt\" 2>&1 {} $C $R", p),
                    format!("cmd /d /c \"<$F {} $C\" $R", p),
                    format!("cmd /d /c call {} $C $R", p),
                    format!("cmd /d /c \"call {} $C\" $R", p),
                    format!("cmd /d /c call \"{}\" $C $R", p),
                    format!("cmd /d /c start {} $C $R", p),
                    format!("cmd /d /c start \"t\" /d C:\\ /wait {} $C $R", p),
                    format!("cmd /d /c start \"\" \"{}\" $C $R", p),
                    format!("{} $C $R", p),
                ] {
                    assert!(plan(&t, &c).is_err_and(|e| e.contains("見つかりません")), "{}: {:?}", t, plan(&t, &c));
                }
                // " で囲めば、そのパスだけを動かそうとする
                assert!(plan(&format!("\"{}\" $C", p), &c).unwrap().runs[0].prog.contains("my tool"));
            }
        }
        for t in [r#"cmd /c ".\my tool\missing" $C"#, r#"cmd /c "my tool.cmd" $C"#, "cmd /c fdmodoki-no-such $C", "cmd /c \"fdmodoki-no-such $C\" $R", "cmd /c my tool $R",
            "cmd /c call my tool $C", "cmd /c start my $C", "cmd /c >out.txt fdmodoki-no-such $C", r"cmd /c $P\my tool\missing.cmd $C", r"$P\my tool\missing.cmd $C", r"cmd /c .\none.cmd $C"] {
            assert!(plan(t, &c).is_err_and(|e| e.contains("見つかりません")), "{}: {:?}", t, plan(t, &c));
        }
        // あるものは動く
        let a = |t: &str| plan(t, &c).unwrap().runs.remove(0).args;
        assert_eq!(a(r#"cmd /c ".\my tool\run.cmd" $C"#), r#"/s /c "".\my tool\run.cmd" a.txt""#);
        assert_eq!(a(r#"cmd /c ".\my tool\run" $C"#), r#"/s /c "".\my tool\run" a.txt""#);
        assert_eq!(a(r#"cmd /c ".\my tool\run.cmd $C" $R"#), r#"/s /c "".\my tool\run.cmd" a.txt""#);
        assert_eq!(a(r#"cmd /c "cd\ & dir/b $C""#), r#"/s /c "cd\ & dir/b a.txt""#);
        let f = a("cmd /c findstr/i x $C").to_lowercase();
        assert!(f.contains(r#"\system32\findstr.exe"/i x a.txt"#), "今のディレクトリの findstr.cmd ではない: {}", f);
        assert_eq!(a(r"cmd /c .\my tool\run.cmd $C >o.txt"), r#"/s /c "".\my tool\run.cmd" a.txt >o.txt""#);
        assert_eq!(a(r"cmd /c .\my release $C"), r#"/s /c "".\my" release a.txt""#);
        assert_eq!(a(r"cmd /c (.\my $C) & d:"), r#"/s /c "( ".\my" a.txt) & d:""#);
        assert_eq!(a(r"cmd /c $P\my.cmd sub\x"), format!(r#"/s /c ""{}\my.cmd" sub\x""#, abs));
        assert_eq!(a(r"cmd /c >o.txt 2>&1 call .\my $C"), r#"/s /c ">o.txt 2>&1 call ".\my" a.txt""#);
        assert_eq!(a(r"cmd /c start /wait .\my tool\run.cmd $C"), r#"/s /c "start "" /wait call ".\my tool\run.cmd" a.txt""#);
        assert_eq!(a(r"cmd /c start /d C:\ .\my tool\run.cmd $C").replace(r"\.\", r"\"), format!(r#"/s /c "start "" /d C:\ call "{}\my tool\run.cmd" a.txt""#, abs));
        assert_eq!(a(r#"cmd /c start "" $F"#), format!(r#"/s /c "start "" {}\a.txt""#, abs));
        assert_eq!(a("cmd /c start https://example.com/ $R"), r#"/s /c "start https://example.com/""#);
        assert_eq!(a("cmd /c d: & dir $R"), r#"/s /c "d: & dir""#);
        let r = plan(r".\my release $C", &c).unwrap().runs.remove(0);
        assert_eq!((r.prog, r.args), (disp_path(&d.join("my.cmd")), "release a.txt".into()));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 本当にバッチファイルを動かして、名前がそのまま届くことを確かめる
    #[test]
    fn batch_gets_names_as_they_are() {
        let d = std::env::temp_dir().join(format!("fdmodoki bat{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let names = ["%CD%.txt", "100%.txt", "%%OS%%.txt", "a ^b %OS%.txt", "plain.txt", "a&md hacked&.txt"];
        let (bat, log) = (d.join("r&un.bat"), d.join("log.txt"));
        std::fs::write(&bat, "@echo off\r\n:n\r\nif %1.==. goto e\r\n>>\"%~dp0tmp.txt\" echo %1\r\nshift\r\ngoto n\r\n:e\r\nren \"%~dp0tmp.txt\" log.txt\r\n").unwrap();
        let c = Ctx { cwd: d.clone(), cur: Some(item("%CD%.txt")), targets: names.iter().map(|n| item(n)).collect() };
        let run = |t: &str, c: &Ctx| {
            let _ = std::fs::remove_file(&log);
            let r = plan(t, c).unwrap().runs.remove(0);
            crate::shell_execute_show(0, None, &r.prog, Some(&r.args), &d, 0 /* SW_HIDE */).unwrap();
            for _ in 0..200 {
                if let Ok(s) = std::fs::read_to_string(&log) {
                    return s.lines().map(|l| l.trim().trim_matches('"').to_string()).collect::<Vec<_>>();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("終わらない: {:?}", r);
        };
        let cmd = |t: &str| run(t, &c);
        let b = format!("\"{}\"", disp_path(&bat));
        assert_eq!(cmd(&format!("{} $T", b)), names);
        assert_eq!(cmd(&format!("{} \"$T\"", b)), names);
        assert_eq!(cmd(&format!("{} $C \"$C\" x$C", b)), ["%CD%.txt", "%CD%.txt", "x%CD%.txt"]);
        // cmd /c でも同じ
        let one = Ctx { cwd: d.clone(), cur: None, targets: vec![item("a&md hacked& %OS%.txt")] };
        assert_eq!(run("cmd /d /c echo $T >tmp.txt & ren tmp.txt log.txt", &one), ["a&md hacked& %OS%.txt"]);
        assert!(!d.join("hacked").exists() && !d.join("hacked&").exists());
        // コマンド全体を " で囲んだ書き方、名前を " で囲んだ書き方、つなげた書き方、実行ファイルを " で囲んだ書き方
        let name = "a b&md hacked& %OS%!CD!^.txt";
        std::fs::write(d.join(name), "OK\r\n").unwrap();
        let here = Ctx { cwd: d.clone(), cur: Some(item(name)), targets: vec![item(name)] };
        for t in [
            r#"cmd /d /c "type $F >tmp.txt & ren tmp.txt log.txt" $R"#,
            r#"cmd /d /c "type "$F" >tmp.txt & ren tmp.txt log.txt""#,
            r#"cmd /d /c type "$P\$C" >tmp.txt & ren tmp.txt log.txt"#,
            r#"cmd /d /c type $P\$T >tmp.txt & ren tmp.txt log.txt"#,
            r#"cmd /d /c "type $F" >tmp.txt & ren tmp.txt log.txt $R"#,
            r#"cmd /d /c "type $F">tmp.txt & ren tmp.txt log.txt $R"#,
            r#"cmd /d /c "type "$F"" >tmp.txt & ren tmp.txt log.txt $R"#,
            r#"cmd /d /c "type $F" >"tmp 1.txt" & ren "tmp 1.txt" log.txt $R"#,
            r#"cmd /d /c "type $F">"tmp 1.txt" & ren "tmp 1.txt" "log.txt" $R"#,
            r#"cmd /d /v:off /c "<$F findstr O >tmp.txt & ren tmp.txt log.txt""#,
        ] {
            assert_eq!(run(t, &here), ["OK"], "{}", t);
        }
        assert_eq!(run(&format!("cmd /d /c {} $T", b), &here), [name]);
        assert_eq!(run(&format!("cmd /d /c {} \"$T\" x", b), &here), [name, "x"]);
        // | では % がもう一度展開されるので、% を含む名前だけ断る
        let name2 = "a b&md hacked& !CD!^.txt";
        std::fs::write(d.join(name2), "OK\r\n").unwrap();
        let here2 = Ctx { cwd: d.clone(), cur: Some(item(name2)), targets: vec![] };
        for t in [
            r#"cmd /d /c "type $F | findstr "O" >"tmp 1.txt" & ren "tmp 1.txt" log.txt" $R"#,
            r#"cmd /d /c "type $F" | findstr "O" >tmp.txt & ren tmp.txt log.txt $R"#,
        ] {
            assert_eq!(run(t, &here2), ["OK"], "{}", t);
            assert!(plan(t, &here).unwrap_err().contains("安全に渡せません"), "{}", t);
        }
        assert_eq!(run(&format!("cmd /d /c {}>nul $T", b), &here), [name]);
        // 組み立て直したものが本当に動く
        // start は cmd /k で動かすので、exit で終わらせないと見えない cmd が残る
        std::fs::write(d.join("my run.bat"), std::fs::read_to_string(&bat).unwrap() + "exit\r\n").unwrap();
        let plain = Ctx { cwd: d.clone(), cur: Some(item("a b.txt")), targets: vec![] };
        for t in [
            r".\my run.bat $C",
            r"cmd /d /c .\my run.bat $C",
            r"cmd /d /c (.\my run.bat $C)",
            r"cmd /d /c >nul 2>&1 call .\my run.bat $C",
            r#"cmd /d /c "call ".\my run.bat" $C""#,
            r#"cmd /d /c ".\my run.bat $C" >nul"#,
            r"cmd /d /c start /b /wait .\my run.bat $C",
            r#"cmd /d /c start "t" /b /wait "$P\my run.bat" $C"#,
        ] {
            assert_eq!(run(&format!("{} $R", t), &plain), ["a b.txt"], "{}", t);
        }
        let b_run = Ctx { cwd: d.clone(), cur: Some(item("r&un.bat")), targets: vec![] };
        for (t, want) in [("cmd /c $F", true), ("cmd /c \"$F\"", true), ("cmd /c \"$P\\$C\"", true)] {
            let a = plan(t, &b_run).unwrap().runs.remove(0).args;
            assert_eq!(a == format!("/s /c \"{}\"", b), want, "{}", a);
        }
        assert!(!d.join("hacked").exists() && !d.join("hacked&").exists());
        // 遅延展開・もう一度読まれる書き方では、特別な文字を含む名前を渡さない
        for t in ["cmd /v:on /c echo $C", "cmd /V /c \"echo $C\"", "cmd /v:off /v:on /c echo $T", "cmd /c call echo $C", "cmd /c \"cmd /c echo $C\""] {
            assert!(plan(t, &here).unwrap_err().contains("安全に渡せません"), "{}", t);
            assert!(plan(t, &ctx(&["Mark 01.dat"])).is_ok(), "{}", t);
        }
        assert_eq!(plan("cmd /c \"dir & pause\" $R", &here).unwrap().runs[0].args, "/s /c \"dir & pause\"");
        assert_eq!(plan("cmd /k $R", &here).unwrap().runs[0].args, "/k");
        // exe には % をそのまま渡す
        assert_eq!(args("$T", &ctx(&["%CD%.txt"])), ["%CD%.txt"]);
        std::thread::sleep(std::time::Duration::from_millis(200));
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
