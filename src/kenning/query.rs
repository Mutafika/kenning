//! 探索コマンド (def / read / find / search / callers / text / outline / stats) と出力整形。

use super::*;

/// 読むだけで開いた db。**drop しない** — 答えたら process ごと終わるので、Engine の drop (munmap と
/// 円柱の解放、enchudb の repo の callers で 1 問の 7% 前後) は OS に任せる。readonly は drop で何も
/// 書かない (schema の persist は書き手だけ)。test は 1 process で何百回も開くので普通に drop する
/// (fd と mmap を溜めない)。
pub(crate) struct RoDb(std::mem::ManuallyDrop<Database>);

impl std::ops::Deref for RoDb {
    type Target = Database;
    fn deref(&self) -> &Database {
        &self.0
    }
}

impl Drop for RoDb {
    fn drop(&mut self) {
        if cfg!(test) {
            // SAFETY: drop はここで 1 回きり、以後 self.0 には触らない
            unsafe { std::mem::ManuallyDrop::drop(&mut self.0) }
        }
    }
}

thread_local! {
    /// 鮮度確認 (maybe_auto_update) が開いて「新しいまま」と確かめた readonly。open_ro が受け取って
    /// 同じ db を 2 回開かない (enchudb の repo で open 1 回 ~0.9ms)。
    pub(crate) static PREOPENED: std::cell::RefCell<Option<(String, Database)>> = const { std::cell::RefCell::new(None) };
}

/// 鮮度を確かめ終えた readonly を open_ro に渡す。update / heal した後の db は渡さない (中身が変わっている)。
pub(crate) fn stash_ro(db_path: &str, db: Database) {
    PREOPENED.with(|p| *p.borrow_mut() = Some((db_path.to_string(), db)));
}

/// index を read-only で開く。無い/壊れているときは backtrace でなく親切に落とす。
pub(crate) fn open_ro(db_path: &str) -> Option<RoDb> {
    // 鮮度確認で開いたものがあればそれを使う (確認済みなので warn_if_stale も要らない)
    if let Some((_, db)) = PREOPENED.with(|p| p.borrow_mut().take_if(|(p, _)| p == db_path)) {
        return Some(RoDb(std::mem::ManuallyDrop::new(db)));
    }
    match Database::open_readonly(db_path) {
        Ok(db) => {
            warn_if_stale(&db, db_path);
            Some(RoDb(std::mem::ManuallyDrop::new(db)))
        }
        Err(e) => {
            eprintln!("# cannot open the index ({db_path}): {e}");
            eprintln!("# first run: kenning index <dir> {db_path}");
            None
        }
    }
}

/// ファイル eid → path のキャッシュ (sym の所在解決に使う)。
pub(crate) fn file_paths<'a>(file_t: &'a Table<'a>) -> Paths<'a> {
    Paths { file_t, seen: Default::default(), all: Default::default() }
}

/// file の eid → path。1 問が触る file は普通数件なので、引かれた分だけ読む (全 file を先に読むと、
/// 答えが 1 行でも repo の大きさに比例して遅くなる)。全件が要る所だけ `all()`。
pub(crate) struct Paths<'a> {
    file_t: &'a Table<'a>,
    /// 読んだ path は process が終わるまで持つ (1 問 1 process なので解放しない)。
    seen: std::cell::RefCell<HashMap<EntityId, Option<&'static String>>>,
    all: std::cell::OnceCell<HashMap<EntityId, String>>,
}

impl Paths<'_> {
    pub(crate) fn get(&self, e: &EntityId) -> Option<&String> {
        if let Some(all) = self.all.get() {
            return all.get(e);
        }
        *self.seen.borrow_mut().entry(*e).or_insert_with(|| {
            let path = if *e == 0 { String::new() } else { txt(self.file_t.entity(*e).get("path")) };
            (!path.is_empty()).then(|| &*Box::leak(Box::new(path)))
        })
    }

    pub(crate) fn all(&self) -> &HashMap<EntityId, String> {
        self.all.get_or_init(|| self.file_t.all().find().unwrap().into_iter().map(|e| (e, txt(self.file_t.entity(e).get("path")))).collect())
    }
}

/// sym 1 行を `path:line<TAB>vis [async] kind Qual::name  (crate) [#test]` に整形。
pub(crate) fn fmt_sym(sym_t: &Table, paths: &Paths, eid: EntityId) -> String {
    let er = sym_t.entity(eid);
    let name = txt(er.get("name"));
    let container = txt(er.get("container"));
    let qual = if container.is_empty() { name } else { format!("{container}::{name}") };
    let kind = kind_name(num(er.get("kind")));
    let vis = match (num(er.get("lang")), num(er.get("vis"))) {
        (LANG_SWIFT, V_CRATE) => "internal",
        (LANG_TS, V_PRIV) if container.is_empty() => "local",
        (_, v) => vis_name(v),
    };
    let asy = if num(er.get("is_async")) == 1 { "async " } else { "" };
    let tst = if num(er.get("is_test")) == 1 { "  #test" } else { "" };
    let crate_ = txt(er.get("crate_"));
    let line = num(er.get("line"));
    let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
    format!("{path}:{line}\t{vis} {asy}{kind} {qual}  ({crate_}){tst}")
}

/// sym 群を path:line 昇順で出力 (limit 超は件数を明示)。with_sig でシグネチャも (hover 相当)。
/// 表示用に source 1 行を整形 (trim + 長行 cap。行末の見切れは … で明示)。
pub(crate) const SRC_LINE_MAX: usize = 110;
pub(crate) fn trim_src(s: &str) -> String {
    let t = s.trim();
    if t.chars().count() > SRC_LINE_MAX {
        format!("{}…", t.chars().take(SRC_LINE_MAX).collect::<String>())
    } else {
        t.to_string()
    }
}

/// query 時の source 行 lookup (best-effort 表示用)。file 単位で読んで cache。
/// index 時と path の前提が食い違う (相対 index で cwd が違う等) 場合は黙って "" —
/// path:line は既に出ているので、本文はあくまで「読みに行く手間を省く」おまけ。
pub(crate) struct SrcLines {
    files: HashMap<String, Option<Vec<String>>>,
}
impl SrcLines {
    fn new() -> Self {
        Self { files: HashMap::new() }
    }
    fn line(&mut self, path: &str, ln: u32) -> String {
        let lines = self.files.entry(path.to_string()).or_insert_with(|| {
            std::fs::read_to_string(path).ok().map(|s| s.lines().map(str::to_string).collect())
        });
        match lines {
            Some(v) if ln >= 1 => v.get(ln as usize - 1).map(|s| trim_src(s)).unwrap_or_default(),
            _ => String::new(),
        }
    }
}

/// "path:line\tin caller" 行に source 本文を付ける (取れなければそのまま)。
pub(crate) fn append_src(base: String, src: String) -> String {
    if src.is_empty() { base } else { format!("{base}\t{src}") }
}

/// 定義行 start (1-indexed) の直上に連なる doc コメント / attr 行まで上に広げた開始行を返す。
/// `read` が `#[derive(…)]` や `///` を定義本体と一緒に見せるため。
pub(crate) fn extend_up(lines: &[&str], start: usize) -> usize {
    let mut s = start;
    while s > 1 {
        let t = lines.get(s - 2).map(|l| l.trim_start()).unwrap_or("");
        if t.starts_with("///") || t.starts_with("#[") {
            s -= 1;
        } else {
            break;
        }
    }
    s
}

pub(crate) fn print_syms(sym_t: &Table, paths: &Paths, eids: &[EntityId], limit: usize, with_sig: bool) {
    let mut rows: Vec<(String, u32, EntityId)> = eids
        .iter()
        .map(|&e| {
            let er = sym_t.entity(e);
            (paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default(), num(er.get("line")), e)
        })
        .collect();
    rows.sort();
    for (_, _, e) in rows.iter().take(limit) {
        let mut line = fmt_sym(sym_t, paths, *e);
        if with_sig {
            let er = sym_t.entity(*e);
            let sig = txt(er.get("sig"));
            if !sig.is_empty() {
                line = format!("{line}\t{sig}");
            }
            let doc = txt(er.get("doc"));
            if !doc.is_empty() {
                line = format!("{line}\t/// {doc}");
            }
        }
        println!("{line}");
    }
    if rows.len() > limit {
        println!("{}", omitted(rows.len(), limit));
    }
}

/// 表示を `limit` で切った時の 1 行。**そのまま打てる件数**を出す (「--limit で全部」だけだと agent が切れた
/// 一覧をそのまま答えにする — 実 agent の A/B で Haiku が 84 件中 50 件で答えた)。
pub(crate) fn omitted(total: usize, limit: usize) -> String {
    format!("… (+{} omitted — all {total} with `--limit {total}` or `--limit 0`)", total.saturating_sub(limit))
}

/// コマンド固有の値付きオプション。値の欠落や二重指定を検索語として処理しない。
pub(crate) fn take_option(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    if args.get(i + 1).is_none_or(|v| v.is_empty() || v.starts_with('-')) || args[i + 1..].iter().any(|a| a == flag) {
        eprintln!("# {flag} requires exactly one value");
        std::process::exit(2);
    }
    args.remove(i);
    Some(args.remove(i))
}

/// `--db <path>` / `--limit <n>` を抜き取り、残りを位置引数として返す。
/// db 未指定なら cwd の repo root から自動導出し、無ければ auto-index・古ければ auto-update まで
/// ここで済ませる (儀式ゼロ: クエリ側は db 管理を考えない)。KENNING_NO_AUTO=1 で魔法を全部止める。
pub(crate) struct Opts {
    pub(crate) db: String,
    pub(crate) limit: usize,
    pub(crate) pos: Vec<String>,
}
pub(crate) fn parse_opts(args: &[String]) -> Opts {
    parse_opts_with_limit(args, 50)
}

pub(crate) fn parse_opts_with_limit(args: &[String], default_limit: usize) -> Opts {
    let mut db = std::env::var("KENNING_DB").ok().filter(|s| !s.is_empty());
    let mut limit = default_limit;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => { i += 1; if let Some(v) = args.get(i) { db = Some(v.clone()); } }
            // `--limit 0` = 上限なし (慣習。0 件表示にすると「全部出す」つもりの指定が黙って空になる)
            "--limit" => { i += 1; if let Some(v) = args.get(i) { limit = match v.parse() { Ok(0) => usize::MAX, Ok(n) => n, Err(_) => default_limit }; } }
            // `-x` を黙って位置引数 (= 検索語 / 名前) にすると、typo した flag が「効いたように見えて
            // 効いていない」結果を返す (search は未知 facet を警告するのにここだけ素通りだった)。
            other if other.starts_with('-') && other.len() > 1 && !other[1..].starts_with(|c: char| c.is_ascii_digit()) => {
                eprintln!("# ignored: unknown flag \"{other}\" (common: --db/--limit; text -e/--and/--files; read --all). To search for it as a term, use a regex with `text -e`");
            }
            other => pos.push(other.to_string()),
        }
        i += 1;
    }
    let no_auto = std::env::var_os("KENNING_NO_AUTO").is_some();
    // 明示 db (--db / env) はそのまま尊重。未指定なら cwd から導出。
    let (db, auto_root) = match db {
        Some(d) => (d, None),
        None => {
            let Some(root) = repo_root_of(".") else {
                eprintln!("# repo root not found (no .git / .sinfo / project manifest between cwd and $HOME; $HOME itself is never a root).");
                eprintln!("# run inside a repo, or pass --db <path> / env KENNING_DB.");
                std::process::exit(2);
            };
            let Some(d) = auto_db_path(&root) else {
                eprintln!("# cannot create ~/.cache/kenning. Pass --db <path>.");
                std::process::exit(2);
            };
            (d, Some(root))
        }
    };
    if !no_auto {
        AUTO_QUIET.store(true, Ordering::Relaxed); // query の前座: stderr は要点 1 行だけ
        // auto-index: 導出 db が無ければこの場で作る (root 既知の時のみ。明示 db は誤爆防止で作らない)。
        if !std::path::Path::new(&db).exists() {
            if let Some(root) = &auto_root {
                eprintln!("# no index → auto full index: {} → {}", root.display(), db);
                // bake 済み .scip が隣に残っていれば (cache prune は意図的に残す) 精度を引き継ぐ。
                ensure_index(&root.to_string_lossy(), &db, scip_sidecar_of(&db).as_deref());
                STALE_CHECKED.store(true, Ordering::Relaxed); // 今作ったばかり = 最新
                // db が 1 つ増えた所で、repo が消えて久しい db を片付ける (cache が溜まり続けない)。
                if let Some(line) = Path::new(&db).parent().and_then(|c| auto_prune(c, AUTO_PRUNE_IDLE_DAYS)) {
                    eprintln!("{line}");
                }
            }
        } else {
            maybe_auto_update(&db, auto_root.as_deref()); // auto-update: 古ければ増分してから答える
        }
    }
    // 直近の bake が失敗しているなら毎回言う (#18: 黙って未 bake の精度で答え続け、7 週間気づけなかった)。
    // 自動 index / update のどの経路でも通る位置で。file を 1 つ読むだけ。
    if let Some(w) = bake_failure_warning(&db) {
        eprintln!("{w}");
    }
    die_quietly_on_broken_pipe();
    Opts { db, limit, pos }
}

/// 答えを書き始める前に SIGPIPE を既定 (黙って終わる) に戻す。Rust は SIGPIPE を無視するので、
/// `kenning … | head` で読み手が先に閉じると println! が `failed printing to stdout: Broken pipe` で
/// panic し exit 101 になっていた (grep / rg は黙って終わる)。呼ぶのは db を書く段 (自動 index /
/// update) を終えた後だけ — そこで殺されても書きかけは残らない。index / update / bake / cache は
/// parse_opts を通らないので無視のまま (書いている最中に殺されない)。
pub(crate) fn die_quietly_on_broken_pipe() {
    #[cfg(unix)]
    // SAFETY: 既定の処理に戻すだけ (handler は登録しない)。この時点で他の thread は SIGPIPE に関与しない
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// index が古ければ増分 update してから返る。lock が取れなければ古いまま警告 (安全側)。
/// stat-walk のみなので通常コストは数 ms。KENNING_NO_STALE=1 でスキップ。
///
/// `auto_root` = db を cwd の repo root から導出した時のその root。これが分かっていれば
/// 鮮度を確認できない db (meta 無しの旧版 / root 不明) は警告でなく **full 再 index で自己修復**
/// する — db は root から一意に導出した派生物なので焼き直して困るものが無い。明示 db
/// (`--db` / env) は他 repo の db を誤って潰しかねないので従来通り警告のみ。
pub(crate) fn maybe_auto_update(db_path: &str, auto_root: Option<&Path>) {
    if std::env::var_os("KENNING_NO_STALE").is_some() {
        return;
    }
    // ここで鮮度は確認 (必要なら更新) される。lock 失敗時も警告は自前で出すので、
    // どの経路でも open_ro 側 warn_if_stale の再 walk は不要。
    STALE_CHECKED.store(true, Ordering::Relaxed);
    let db = match Database::open_readonly(db_path) {
        Ok(db) => db,
        // 開けない db も (root が分かるなら) 焼き直す。probe_meta の Err と同じ理屈で、
        // db は root から一意に導出した派生物なので焼き直して困るものが無い。
        // ここに来る主役は **enchudb v10 で on-disk format が directory になったこと**:
        // 旧 binary が残した v9 の 1 ファイル db は open 段階で弾かれる (書込み lock を
        // 取る前に弾かれるので旧 db は 1 byte も変更されない = 旧 binary で開き直せる)。
        // 破損・書きかけも同じ扱いで良い。明示 db は他 repo のものを潰しかねないので警告のみ。
        Err(e) => {
            match auto_root {
                Some(r) => heal_full_reindex(&r.to_string_lossy(), db_path, &format!("cannot open the index ({e})")),
                // 黙って返ると「鮮度を確認した上で最新」と区別が付かない (#13)。
                None => eprintln!("# ⚠ cannot open the index, so freshness is unchecked ({db_path}: {e}) → results may be stale."),
            }
            return;
        }
    };
    let probed = probe_meta(&db).map(|m| (m, load_known(&db), scip_stale_files(&db)));
    let ((root, built_at, ver), known, bake_stale) = match probed {
        Ok(v) => v,
        Err(why) => {
            drop(db); // readonly を閉じてから焼き直す
            match auto_root {
                Some(r) => heal_full_reindex(&r.to_string_lossy(), db_path, &why),
                None => eprintln!("# ⚠ {why} → freshness unchecked. Rebuild with `kenning index <repo>`."),
            }
            return;
        }
    };
    if ver != INDEX_VER {
        // 版違い: ファイル無変更でも full 再 index (増分は旧値と新値が混ざる)。open せず直接 heal —
        // update 経路に流すと「増分 update 失敗 (旧 schema?)」の紛らわしい 2 行目が出る。
        drop(db);
        heal_full_reindex(&root, db_path, &format!("index format is outdated (v{ver} → v{INDEX_VER})"));
        return;
    }
    // vup / commit (節目) が bake 以降に進んでいれば焼き直す。ファイル無変更の query でも見る必要がある
    // (vup はファイルを変えないので、下の鮮度ゲートは Fresh で素通りする)。
    if let Some(upd) = bake_stale {
        maybe_milestone_bake(db_path, &root, upd);
    }
    // mtime は巻き戻る (git checkout / rsync / touch -t) ので、若い db だけ mtime を信じ、古い db は
    // 一度 hash 差分で答え合わせする (update 側が全ファイル読んで比較する)。
    let young = age_days(built_at) * 86_400 < TRUST_MTIME_MAX_AGE;
    // dir ゲート: 既知 dir / file の stat だけで判定し、walk は dir に増減があった時だけ (update 側で回す。
    // 削除だけの変更も walk で拾う)。dir 表の無い旧 index は INDEX_VER 違いで上の heal に落ちている。
    let (why_old, scan) = match known.as_ref().map(|k| fs_gate(k, built_at)) {
        // 新しいまま = 今開いている readonly がそのまま答えに使える。open_ro に渡して 2 回目の open を省く。
        Some(Gate::Fresh) if young => return stash_ro(db_path, db),
        Some(Gate::Fresh) => ("index is old (mtimes look current; verifying hashes to be safe)".to_string(), UpdateScan::Walk { trust_mtime: false }),
        Some(Gate::Stale(files)) if young => (format!("{} file(s) edited", files.len()), UpdateScan::Stale(files)),
        Some(Gate::Stale(_)) => ("index is old (verifying all hashes to be safe)".to_string(), UpdateScan::Walk { trust_mtime: false }),
        Some(Gate::DirsChanged) | None => ("directories changed".to_string(), UpdateScan::Walk { trust_mtime: young }),
    };
    drop(db); // readonly を閉じてから書込 open する (更新後の答えは open_ro が開き直して読む)
    match Database::open(db_path) {
        Ok(db) => {
            if !quiet() {
                eprintln!("# {why_old} → incremental auto-update ({root})");
            }
            update_with_heal(db, &root, db_path, scan, &why_old); // 旧 schema なら full 再 index で自己修復
        }
        Err(e) => {
            eprintln!("# ⚠ index is {} day(s) old but the lock is unavailable ({e}) → answering from the stale index. Run `kenning update` later.", age_days(built_at));
        }
    }
}

/// `def <name>` — 名前の定義位置。grep の全マッチではなく sym の等値一撃。
pub fn cmd_def(args: &[String]) {
    let o = parse_opts(args);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning def <name> [container] [crate:X] [path:S] [--db P] [--limit N]");
        return;
    };
    // 絞り込みは search の facet に渡す (read / callers と同じ書き方、黙って捨てない)。素の語は container。
    let mut facets = vec![format!("name:{name}")];
    for a in &o.pos[1..] {
        facets.push(match a.split_once(':') {
            Some(("crate" | "path" | "container" | "lang", _)) => a.clone(),
            _ => format!("container:{a}"),
        });
    }
    run_search(&o.db, &facets, o.limit, true); // def = hover 相当で sig も
}

/// `read` — 定義本体をそのまま出す (`def` → Read の 2 手を 1 手に)。3 つの形:
/// - `read <name> [container] [crate:X] [path:S] [--all]` — 同名が複数なら container / crate / path で絞る
///   か `--all` で全部出す (同名 symbol で grep に戻る最大の原因だったので、絞り方を増やした)
/// - `read <path>:<line>` — その行を囲む item の本体 (`grep -n "fn X"` → `sed -n` の代わり)。
///   非 Rust ならその行を含む見出し / [table] 配下
/// - `read <path>:<from>-<to>` — 行範囲 (`sed -n 'A,Bp'` の代わり)。跨ぐ定義 / 見出しを頭に列挙する
/// - `read <file.md>#<見出し>` — 見出し配下 (toml は `[table]`、yaml はキー)。CHANGELOG を awk で切る代わり
///
/// Read tool と違い「その item の範囲だけ」なので token も節約。範囲は index 済みの
/// line..end_line + 直上の doc/attr 行 (query 時に上へ拡張)。
pub fn cmd_read(args: &[String]) {
    let all = args.iter().any(|a| a == "--all");
    let mut rest: Vec<String> = args.iter().filter(|a| *a != "--all").cloned().collect();
    let max_lines = match take_option(&mut rest, "--max-lines") {
        None => READ_MAX_LINES,
        Some(n) => match n.parse::<usize>() {
            Ok(0) => usize::MAX,
            Ok(n) => n,
            Err(_) => {
                eprintln!("# --max-lines requires a non-negative integer (0 = unlimited)");
                std::process::exit(2);
            }
        },
    };
    let o = parse_opts(&rest);
    let Some(first) = o.pos.first() else {
        eprintln!("usage: kenning read <name> [container] [crate:X] [path:S] [--all] | read <path>:<line> | read <path>:<from>-<to> | read <file>#<heading>  [--max-lines N] [--db P]");
        return;
    };
    if let Some((p, a, b)) = split_path_range(first) {
        run_read_range(&o.db, p, a, b, max_lines);
        return;
    }
    if let Some((p, l)) = split_path_line(first) {
        run_read_at(&o.db, p, l, max_lines);
        return;
    }
    if let Some((p, h)) = first.split_once('#')
        && looks_like_path(p)
    {
        run_read_section(&o.db, p, h, max_lines);
        return;
    }
    // `read <path>` (行も見出しも無し) = file 全体は Read tool の仕事。「定義が無い」+ 近い symbol 名を
    // 返すと嘘になるので、outline を出して `:<line>` / `#<見出し>` へ誘導する。
    if looks_like_path(first) {
        eprintln!("# {first} is a file → showing its outline (bodies: read <path>:<line> / read <file>#<heading>; whole file: Read)");
        run_outline(&o.db, first, o.limit);
        return;
    }
    run_read(&o.db, first, &Narrow::parse(&o.pos[1..]), all, o.limit, max_lines);
}

/// 同名定義の絞り込み `[container] [crate:X] [path:S]` (read / callers 共通)。自由関数は container が
/// 空なので、同名が複数あれば `path:` / `crate:` でしか絞れない。
#[derive(Default)]
pub(crate) struct Narrow<'a> {
    container: Option<&'a str>,
    crate_f: Option<&'a str>,
    path_f: Option<&'a str>,
    lang: Option<&'a str>,
}

impl<'a> Narrow<'a> {
    pub(crate) fn parse(args: &'a [String]) -> Self {
        let mut n = Narrow::default();
        for a in args {
            match a.split_once(':') {
                Some(("crate", v)) => n.crate_f = Some(v),
                Some(("path", v)) => n.path_f = Some(v),
                Some(("lang", v)) => n.lang = Some(v),
                Some(("container", v)) => n.container = Some(v),
                _ if n.container.is_none() => n.container = Some(a.as_str()),
                _ => eprintln!("# ignored: {a} (only one container; narrow further with crate: / path:)"),
            }
        }
        n
    }

    /// 名前 (修飾名も可) に一致し、絞り込みを満たす定義。
    pub(crate) fn defs(&self, sym_t: &Table, paths: &Paths, name: &str) -> Vec<EntityId> {
        let mut defs = defs_of(sym_t, name, self.container);
        if let Some(lang) = self.lang.map(code_lang) {
            defs.retain(|&e| num(sym_t.entity(e).get("lang")) == lang);
        }
        if let Some(c) = self.crate_f {
            defs.retain(|&e| txt(sym_t.entity(e).get("crate_")) == c);
        }
        if let Some(p) = self.path_f {
            defs.retain(|&e| paths.get(&ref_of(sym_t.entity(e).get("file"))).is_some_and(|f| f.contains(p)));
        }
        defs
    }

    /// 「(container=X, path~S)」形の注記 (絞り込みが無ければ空)。
    pub(crate) fn describe(&self) -> String {
        let filt: Vec<String> = [self.container.map(|c| format!("container={c}")), self.crate_f.map(|c| format!("crate={c}")), self.path_f.map(|p| format!("path~{p}")), self.lang.map(|l| format!("lang={l}"))]
            .into_iter()
            .flatten()
            .collect();
        if filt.is_empty() { String::new() } else { format!(" ({})", filt.join(", ")) }
    }

    /// container 以外の絞り込みがあるか (あれば同名が複数でも要約表にせず、絞った結果を出す)。
    pub(crate) fn is_set(&self) -> bool {
        self.container.is_some() || self.crate_f.is_some() || self.path_f.is_some() || self.lang.is_some()
    }
}

/// `<path>:<from>-<to>` 形か。範囲 read (`sed -n 'A,Bp'` の代わり) の入口。
/// file 名に `-` があっても壊れない (`:` の後ろだけを見る)。逆順で書かれたら黙って直す。
pub(crate) fn split_path_range(s: &str) -> Option<(&str, usize, usize)> {
    let (p, r) = s.rsplit_once(':')?;
    let (a, b) = r.split_once('-')?;
    let n = |v: &str| v.parse::<usize>().ok().filter(|&n| n > 0);
    let (a, b) = (n(a)?, n(b)?);
    looks_like_path(p).then_some((p, a.min(b), a.max(b)))
}

/// `<path>:<line>` 形か (末尾が数字で、前半が path らしい)。symbol 名に `:` は無いので衝突しない。
pub(crate) fn split_path_line(s: &str) -> Option<(&str, usize)> {
    let (p, l) = s.rsplit_once(':')?;
    let line = l.parse::<usize>().ok().filter(|&n| n > 0)?;
    looks_like_path(p).then_some((p, line))
}

pub(crate) fn looks_like_path(s: &str) -> bool {
    !s.is_empty() && (s.contains('/') || s.contains('.'))
}

/// file の解決 (outline / read 共通): 完全一致 → 末尾一致 (`src/lib.rs` で index の絶対 path に当たる)。
pub(crate) fn find_file(file_t: &Table, paths: &Paths, arg: &str) -> Option<EntityId> {
    match file_t.where_eq("path", arg).find_one().unwrap() {
        Some(e) => Some(e),
        None => {
            let mut hits: Vec<(&String, EntityId)> = paths.all().iter().filter(|(_, p)| p.ends_with(arg)).map(|(e, p)| (p, *e)).collect();
            hits.sort();
            hits.first().map(|(_, e)| *e)
        }
    }
}

/// sym の本体を `path:line<TAB>詳細` の見出し + 行番号付きで出す (read の中核)。
pub(crate) fn print_sym_body(sym_t: &Table, paths: &Paths, eid: EntityId, max_lines: usize) {
    let er = sym_t.entity(eid);
    let path = paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default();
    let start = num(er.get("line")) as usize;
    let end = (num(er.get("end_line")) as usize).max(start);
    println!("{}", fmt_sym(sym_t, paths, eid));
    let Ok(src) = std::fs::read_to_string(&path) else {
        println!("# cannot read source: {path} (cwd differs from index time? index with a full path)");
        return;
    };
    let lines: Vec<&str> = src.lines().collect();
    let s = extend_up(&lines, start);
    print_lines(&path, &lines, s, end, max_lines);
}

/// lines[s..=e] (1-indexed) を行番号付きで出す。長大なら max_lines で打ち切って続きの Read を案内。
pub(crate) fn print_lines(path: &str, lines: &[&str], s: usize, e: usize, max_lines: usize) {
    let e = e.min(lines.len());
    let shown_end = e.min(s.saturating_add(max_lines - 1));
    for (i, l) in lines.iter().enumerate().take(shown_end).skip(s.saturating_sub(1)) {
        println!("{:>5}\t{l}", i + 1);
    }
    if shown_end < e {
        // 続きも kenning で読める (範囲 read があるので Read tool に投げ直さなくていい)。
        println!("# … long item, cut at {max_lines} lines (+{} more). Continue: `read {path}:{}-{e}`", e - shown_end, shown_end + 1);
    }
}

/// `read <path>:<from>-<to>` — 行範囲をそのまま (`sed -n 'A,Bp'` の代わり)。
/// 隣接する複数 item をまとめて見たい時に `read <path>:<line>` (1 item) では足りないので置いた。
/// ただの切り出しなら sed と同じなので、**範囲が跨ぐ定義 / 見出しを頭に列挙**する
/// (「今どこを読んでいるか」が 1 行で分かる = 追いの outline を 1 回消す)。
pub(crate) fn run_read_range(db_path: &str, path_arg: &str, from: usize, to: usize, max_lines: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let paths = file_paths(&file_t);
    let Some(fe) = find_file(&file_t, &paths, path_arg) else {
        println!("# file not found: {path_arg}");
        return;
    };
    let path = paths.get(&fe).cloned().unwrap_or_default();
    let lang = num(file_t.entity(fe).get("lang"));
    let Ok(src) = std::fs::read_to_string(&path) else {
        println!("# cannot read source: {path}");
        return;
    };
    let lines: Vec<&str> = src.lines().collect();
    if from > lines.len() {
        println!("# {path}:{from}-{to} is outside the file (only {} lines)", lines.len());
        return;
    }
    let to = to.min(lines.len());
    // 範囲が触れる物の列挙: Rust は定義 (行が重なる sym)、非 Rust は見出し (範囲内で始まる物 + 頭を囲む物)。
    let covered: Vec<String> = if has_symbols(lang) {
        let mut v: Vec<(usize, String)> = sym_t
            .all()
            .where_ref("file", fe)
            .find()
            .unwrap()
            .into_iter()
            .filter_map(|e| {
                let er = sym_t.entity(e);
                let (s0, e0) = (num(er.get("line")) as usize, num(er.get("end_line")) as usize);
                (s0 <= to && from <= e0.max(s0)).then(|| (s0, sym_qual(&sym_t, e)))
            })
            .filter(|(_, q)| !q.is_empty())
            .collect();
        v.sort();
        v.into_iter().map(|(_, q)| q).collect()
    } else {
        let cs = text_containers(lang, &src);
        let head = cs.partition_point(|(l, _)| (*l as usize) <= from);
        cs.iter()
            .enumerate()
            .filter(|(i, (l, _))| (*i + 1 == head) || ((*l as usize) > from && (*l as usize) <= to))
            .map(|(_, (_, name))| name.clone())
            .collect()
    };
    let n = to + 1 - from;
    let what = match covered.len() {
        0 => String::new(),
        k if k <= 6 => format!(" — {}", covered.join(", ")),
        k => format!(" — {}, …+{}", covered[..6].join(", "), k - 6),
    };
    println!("{path}:{from}	{n} lines ({from}-{to}){what}");
    print_lines(&path, &lines, from, to, max_lines);
}

/// `read <path>:<line>` — その行を囲む item (Rust) / 見出し配下 (非 Rust)。囲む物が無ければ前後 20 行。
pub(crate) fn run_read_at(db_path: &str, path_arg: &str, line: usize, max_lines: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let paths = file_paths(&file_t);
    let Some(fe) = find_file(&file_t, &paths, path_arg) else {
        println!("# file not found: {path_arg}");
        return;
    };
    let path = paths.get(&fe).cloned().unwrap_or_default();
    let lang = num(file_t.entity(fe).get("lang"));
    if has_symbols(lang) {
        // 囲む item = line <= L <= end_line を満たす中で開始行が最大のもの (impl 内 method なら method)
        let best = sym_t
            .all()
            .where_ref("file", fe)
            .find()
            .unwrap()
            .into_iter()
            .filter(|&e| {
                let er = sym_t.entity(e);
                let (s, en) = (num(er.get("line")) as usize, num(er.get("end_line")) as usize);
                s <= line && line <= en.max(s)
            })
            .max_by_key(|&e| num(sym_t.entity(e).get("line")));
        if let Some(e) = best {
            print_sym_body(&sym_t, &paths, e, max_lines);
            return;
        }
    }
    let Ok(src) = std::fs::read_to_string(&path) else {
        println!("# cannot read source: {path}");
        return;
    };
    let lines: Vec<&str> = src.lines().collect();
    if !has_symbols(lang) {
        let containers = text_containers(lang, &src);
        let idx = containers.partition_point(|(l, _)| (*l as usize) <= line);
        if idx > 0 {
            let (s, e) = section_range(&containers, idx - 1, lang, lines.len());
            println!("{path}:{s}\t(in {})", containers[idx - 1].1);
            print_lines(&path, &lines, s, e, max_lines);
            return;
        }
    }
    println!("# no enclosing definition at {path}:{line} → showing ±20 lines");
    print_lines(&path, &lines, line.saturating_sub(20).max(1), line.saturating_add(20), max_lines);
}

/// `read <file>#<見出し>` — 見出し (toml は [table]、yaml はキー) 配下を出す。部分一致・大小無視。複数なら一覧。
pub(crate) fn run_read_section(db_path: &str, path_arg: &str, heading: &str, max_lines: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let paths = file_paths(&file_t);
    let Some(fe) = find_file(&file_t, &paths, path_arg) else {
        println!("# file not found: {path_arg}");
        return;
    };
    let path = paths.get(&fe).cloned().unwrap_or_default();
    let lang = num(file_t.entity(fe).get("lang"));
    let Ok(src) = std::fs::read_to_string(&path) else {
        println!("# cannot read source: {path}");
        return;
    };
    let containers = text_containers(lang, &src);
    if containers.is_empty() {
        println!("# {path} has no headings (supported: md #, toml [table], yaml keys). Use `read {path_arg}:<line>`.");
        return;
    }
    // 一致は「その見出し自身の題」で見る (階層全体だと親の題が子にも含まれて全部当たる)。
    let h = heading.to_lowercase();
    let hits: Vec<usize> = (0..containers.len()).filter(|&i| section_title(&containers[i].1, lang).to_lowercase().contains(&h)).collect();
    match hits.as_slice() {
        [] => {
            println!("# no heading matching \"{heading}\" in {path}. Headings:");
            for (l, c) in containers.iter().take(50) {
                println!("{path}:{l}\t{c}");
            }
        }
        [i] => {
            let lines: Vec<&str> = src.lines().collect();
            let (s, e) = section_range(&containers, *i, lang, lines.len());
            println!("{path}:{s}\t{}", containers[*i].1);
            print_lines(&path, &lines, s, e, max_lines);
        }
        many => {
            println!("# \"{heading}\" matches {} headings. Narrow it or use `read {path_arg}:<line>`:", many.len());
            for &i in many {
                println!("{path}:{}\t{}", containers[i].0, containers[i].1);
            }
        }
    }
}

/// 階層文字列から見出し自身の題を取り出す (md: `A > B > C` の C、yaml: `a.b.c` の c、toml: そのまま)。
pub(crate) fn section_title(c: &str, lang: u32) -> &str {
    match lang {
        LANG_MD => c.rsplit(" > ").next().unwrap_or(c),
        LANG_YAML => c.rsplit('.').next().unwrap_or(c),
        _ => c,
    }
}

/// containers[i] の配下の行範囲 (1-indexed, 両端含む): 次の「同じか浅い深さ」の見出しの直前まで。
pub(crate) fn section_range(containers: &[(u32, String)], i: usize, lang: u32, n_lines: usize) -> (usize, usize) {
    let depth = |c: &str| match lang {
        LANG_MD => c.matches(" > ").count(),
        LANG_YAML => c.matches('.').count(),
        _ => 0,
    };
    let d = depth(&containers[i].1);
    let end = containers[i + 1..].iter().find(|(_, c)| depth(c) <= d).map(|(l, _)| *l as usize - 1).unwrap_or(n_lines);
    (containers[i].0 as usize, end.max(containers[i].0 as usize))
}

/// 一度に出す本体の上限行数。超える item は頭からここまで + 続きの Read 案内 (暴発防止)。
pub(crate) const READ_MAX_LINES: usize = 400;

pub(crate) fn run_read(db_path: &str, name: &str, narrow: &Narrow, all: bool, limit: usize, max_lines: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let paths = file_paths(&file_t);

    let defs = narrow.defs(&sym_t, &paths, name);
    if defs.is_empty() {
        println!("# \"{name}\" is not defined in the index{}.", narrow.describe());
        suggest_similar(&sym_t, &paths, name);
        return;
    }
    if defs.len() > 1 && !all {
        println!(
            "# \"{name}\" has {} same-named definitions. Narrow: `read {name} <container>` (`-` = free fn) / `crate:<crate>` / `path:<part of path>`; show all with `--all`:",
            defs.len()
        );
        print_syms(&sym_t, &paths, &defs, limit, true);
        return;
    }
    for (i, &e) in defs.iter().enumerate() {
        if i > 0 {
            println!();
        }
        print_sym_body(&sym_t, &paths, e, max_lines);
    }
}

/// `find <substr>` — symbol 名の部分一致 (大文字小文字無視)。exact な `def` の補完 = 名前の発見用。
/// ファイル名 (basename) の部分一致も併せて返す (`find . -name '*X*'` 相当。symbol 軸だけだと
/// 「あのファイルどこ」に答えられず ls/find に落ちていた)。
/// tag 等値では引けないので sym 全走査 (数千件なので µs–ms)。
pub fn cmd_find(args: &[String]) {
    let o = parse_opts(args);
    let Some(needle) = o.pos.first() else {
        eprintln!("usage: kenning find <substr> [--db P] [--limit N]");
        return;
    };
    let needle = needle.to_lowercase();
    let Some(db) = open_ro(&o.db) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let paths = file_paths(&file_t);
    let mut files = paths.all().clone();
    let lang = o.pos[1..].iter().find_map(|a| a.strip_prefix("lang:")).map(code_lang);
    if let Some(l) = lang {
        files.retain(|&e, _| num(file_t.entity(e).get("lang")) == l);
    }
    let hits: Vec<EntityId> = sym_t
        .all()
        .find()
        .unwrap()
        .into_iter()
        .filter(|&e| lang.is_none_or(|l| num(sym_t.entity(e).get("lang")) == l))
        .filter(|&e| txt(sym_t.entity(e).get("name")).to_lowercase().contains(&needle))
        .collect();
    println!("# {} symbols  [name ~ \"{needle}\"]", hits.len());
    print_syms(&sym_t, &paths, &hits, o.limit, false);
    print_file_hits(&file_t, &files, &needle, o.limit);
}

/// `find` のファイル名一致部分 — basename 一致を `path<TAB>L loc` で (outline <dir> と同じ形)。
pub(crate) fn print_file_hits(file_t: &Table, paths: &HashMap<EntityId, String>, needle: &str, limit: usize) {
    let mut fhits: Vec<(&String, EntityId)> = paths
        .iter()
        .filter(|(_, p)| p.rsplit('/').next().unwrap_or(p).to_lowercase().contains(needle))
        .map(|(e, p)| (p, *e))
        .collect();
    if fhits.is_empty() {
        return;
    }
    fhits.sort();
    println!("# {} files  [file name ~ \"{needle}\"]", fhits.len());
    for (p, e) in fhits.iter().take(limit) {
        println!("{p}\t{} loc", num(file_t.entity(*e).get("loc")));
    }
    if fhits.len() > limit {
        println!("{}", omitted(fhits.len(), limit));
    }
}

/// `search kind:fn vis:pub crate:… container:… async:1 …` — faceted 等値 AND。
pub fn cmd_search(args: &[String]) {
    let lexical = !args.iter().any(|a| a == "--no-lexical");
    let o = parse_opts(&args.iter().filter(|a| *a != "--no-lexical").cloned().collect::<Vec<_>>());
    if o.pos.is_empty() {
        eprintln!("usage: kenning search <facet...> [--no-lexical]  e.g. kind:method vis:pub calls:unwrap");
        eprintln!("  facet: name: kind:(fn|method|struct|enum|trait|const) vis:(pub|crate|restricted|priv)");
        eprintln!("         async:(0|1) test:(0|1) traitimpl:(0|1) crate: container: module: path:(substring)");
        eprintln!("         attr:<substr>  attribute substring (deprecated / allow(dead_code) / serde / cfg(...))");
        eprintln!("         reachable:(0|1)  reachability from live roots (pub/test/trait impls/main/item macros)");
        eprintln!("         callers:<n> namecalls:<n>  (incoming call counts; `callers:0 namecalls:0` = unused candidates)");
        eprintln!("         calls:<name>  (symbols whose body calls <name> = edge × facet AND, impossible with grep)");
        eprintln!("         unsafe:(1|fn|block|0)  unsafe fn / safe fn with an unsafe block (soundness boundary)");
        eprintln!("         self:(ref|mut|owned|none)  receiver &self / &mut self / self / none");
        eprintln!("         reaches:<X> reachable-from:<X>  symbols that reach X / are reached from X (transitive impact / callees, ANDed)");
        return;
    }
    run_search_opt(&o.db, &o.pos, o.limit, false, lexical);
}

pub(crate) fn run_search(db_path: &str, facets: &[String], limit: usize, with_sig: bool) {
    run_search_opt(db_path, facets, limit, with_sig, true)
}

/// `lexical` = 未使用候補を字句照合で裏取りするか (`--no-lexical` で切る)。
/// `search` の絞り込み (facet の AND)。`uncovered` も同じ facet で候補を絞るので共用。
pub(crate) struct SearchHits {
    pub(crate) hits: Vec<EntityId>,
    pub(crate) applied: Vec<String>,
    /// 被呼び出し 0 / 到達不能を聞いた (= 「呼ばれていない」の但し書きを出す)。
    pub(crate) zero_query: bool,
}

pub(crate) fn search_hits(db: &Database, sym_t: &Table, call_t: &Table, paths: &Paths, facets: &[String], lexical: bool) -> SearchHits {
    let mut q = sym_t.all();
    let mut applied: Vec<String> = Vec::new();
    let mut calls_filters: Vec<String> = Vec::new(); // calls:X = 本体で X を呼ぶ sym に絞る (edge facet)
    // 被呼び出し数の facet。`callers:0 namecalls:0` = 誰からも呼ばれていない = 未使用候補を 1 手で。
    let (mut want_callers, mut want_namecalls): (Option<usize>, Option<usize>) = (None, None);
    let mut want_reachable: Option<bool> = None;
    let mut unsafe_any = false;
    let mut reach_filters: Vec<(bool, String)> = Vec::new(); // (前向き?, 起点名) — reaches: / reachable-from: (#7) // unsafe:1 = unsafety が fn か block (等値 facet 2 つの OR なので後で濾す)
    let mut path_filters: Vec<String> = Vec::new(); // path:X = 定義 file の部分一致 (複数は OR)
    let mut attr_filters: Vec<String> = Vec::new(); // attr:X = 属性文字列の部分一致 (複数は AND)
    for f in facets {
        let Some((k, v)) = f.split_once(':') else {
            eprintln!("# ignored: \"{f}\" (use key:value)");
            continue;
        };
        match k {
            // name:Type::method も受ける (def の入口。container facet が別に来ていればそちらが優先)。
            "name" => {
                let (n, c) = split_qualified(v);
                q = q.where_eq("name", n);
                applied.push(format!("name={n}"));
                if let Some(c) = c.filter(|_| !facets.iter().any(|f| f.starts_with("container:"))) {
                    q = q.where_eq("container", container_arg(c));
                    applied.push(format!("container={c}"));
                }
            }
            "lang" => { q = q.where_eq("lang", code_lang(v)); applied.push(format!("lang={v}")); }
            "kind" => match kind_code(v) {
                Some(c) => { q = q.where_eq("kind", c); applied.push(format!("kind={v}")); }
                None => eprintln!("# ignored: unknown kind \"{v}\" (fn/method/struct/enum/trait/const/class/interface/type/protocol/actor/property/extension)"),
            },
            "vis" => match vis_code(v) {
                Some(c) => { q = q.where_eq("vis", c); applied.push(format!("vis={v}")); }
                None => eprintln!("# ignored: unknown vis \"{v}\" (pub/crate/restricted/priv)"),
            },
            "async" => { q = q.where_eq("is_async", bool01(v)); applied.push(format!("async={v}")); }
            "test" => { q = q.where_eq("is_test", bool01(v)); applied.push(format!("test={v}")); }
            // trait 実装の method は trait 経由で呼ばれるので `callers:0` が構造的に真になる。
            // `traitimpl:0` で外すと「本当に誰も使っていない候補」だけが残る。
            "traitimpl" => { q = q.where_eq("trait_impl", bool01(v)); applied.push(format!("traitimpl={v}")); }
            // unsafe:1 = unsafe fn か本体に unsafe block / unsafe:fn / unsafe:block (健全性の境界) / unsafe:0 (#6)
            "unsafe" => match v {
                "1" => { unsafe_any = true; applied.push("unsafe=1".into()); }
                _ => match UNSAFE_NAMES.iter().position(|n| *n == v) {
                    Some(c) => { q = q.where_eq("unsafety", c as u32); applied.push(format!("unsafe={v}")); }
                    None => eprintln!("# ignored: unknown unsafe \"{v}\" (1/fn/block/0)"),
                },
            },
            // self:ref (&self) / self:mut (&mut self) / self:owned (self) / self:none (関連関数・自由関数) (#5)
            "self" => match RECV_NAMES.iter().position(|n| *n == v) {
                Some(c) => { q = q.where_eq("recv", c as u32); applied.push(format!("self={v}")); }
                None => eprintln!("# ignored: unknown self \"{v}\" (ref/mut/owned/none)"),
            },
            // 属性の部分一致 (`attr:deprecated` / `attr:allow(dead_code)` / `attr:serde`)。
            // 特定属性を特別扱いしないので、廃止予定 API の利用調査にも dead 判定の裏取りにも効く。
            "attr" => { attr_filters.push(v.to_lowercase()); applied.push(format!("attr~{v}")); }
            // 到達可能性 (live root からの前向き伝播)。`reachable:0` = 消せる候補の本命。
            // 入次数 0 (`callers:0`) と違い、鎖や相互再帰で繋がった dead な塊も 1 パスで出る。
            "reachable" => { want_reachable = Some(bool01(v) == 1); applied.push(format!("reachable={v}")); }
            "crate" => { q = q.where_eq("crate_", v); applied.push(format!("crate={v}")); }
            "container" => { q = q.where_eq("container", container_arg(v)); applied.push(format!("container={v}")); }
            "module" => { q = q.where_eq("module", v); applied.push(format!("module={v}")); }
            "calls" => { calls_filters.push(v.to_string()); applied.push(format!("calls={v}")); }
            // 到達性を facet に (#7): graph 系の集合と他の facet を AND できる。edge は impact と同じ確定 + 値渡し参照。
            // reaches:X = X に (推移的に) 届く sym (impact X の集合) / reachable-from:X = X から届く sym (callees の推移閉包)
            "reaches" => { reach_filters.push((false, v.to_string())); applied.push(format!("reaches={v}")); }
            "reachable-from" | "from" => { reach_filters.push((true, v.to_string())); applied.push(format!("reachable-from={v}")); }
            // path: は text / read と同じ「file path の部分一致」。ここだけ無いと
            // 「graph.rs の pub fn」が 1 手で出せず grep + search の 2 手になっていた。
            "path" | "file" => { path_filters.push(v.to_string()); applied.push(format!("path={v}")); }
            // 逆向きの edge facet: 「何本の呼び出しに指されているか」。
            // callers = 確実 (callee_sym 逆引き、誤りなし) / namecalls = 名前一致 (未解決の候補込み)。
            // 両方 0 = 名前ごと誰も呼んでいない → 消せる候補。callers だけ 0 は「未解決の呼び出しかも」。
            "callers" | "namecalls" => match v.parse::<usize>() {
                Ok(n) => {
                    if k == "callers" { want_callers = Some(n) } else { want_namecalls = Some(n) }
                    applied.push(format!("{k}={n}"));
                }
                Err(_) => eprintln!("# ignored: {k}:\"{v}\" must be a number (e.g. {k}:0)"),
            },
            _ => eprintln!("# ignored: unknown facet key \"{k}\" (name/lang/kind/vis/async/test/unsafe/self/crate/container/module/calls/path/reachable/reaches/reachable-from/callers/namecalls/attr/traitimpl)"),
        }
    }
    let mut hits = q.find().unwrap();
    if unsafe_any {
        hits.retain(|&e| matches!(num(sym_t.entity(e).get("unsafety")), 1 | 2));
    }
    for f in &attr_filters {
        hits.retain(|&e| txt(sym_t.entity(e).get("attrs")).to_lowercase().contains(f.as_str()));
    }
    if !path_filters.is_empty() {
        hits.retain(|&e| {
            let p = paths.get(&ref_of(sym_t.entity(e).get("file"))).cloned().unwrap_or_default();
            path_filters.iter().any(|f| p.contains(f.as_str()))
        });
    }
    let mut dead_set: HashSet<EntityId> = HashSet::new();
    if let Some(want) = want_reachable {
        dead_set = dead_by_elimination(call_t, sym_t);
        hits.retain(|e| num(sym_t.entity(*e).get("lang")) == LANG_RUST && dead_set.contains(e) != want);
    }
    // 被呼び出し数で絞る。列は自動 index 済みなので 1 sym あたり等値 count の 2 発で済む
    // (全 call を舐めない)。267 sym の repo で数 ms。
    if want_callers.is_some() || want_namecalls.is_some() {
        hits.retain(|&e| {
            if let Some(n) = want_callers
                && call_t.where_eq("callee_sym", Value::Ref(e)).count().unwrap_or(0) != n
            {
                return false;
            }
            if let Some(n) = want_namecalls {
                let name = txt(sym_t.entity(e).get("name"));
                let lang = num(sym_t.entity(e).get("lang"));
                let matches = call_t.where_eq("callee", name.as_str()).where_eq("lang", lang);
                let count = if lang == LANG_RUST { matches.count().unwrap_or(0) } else {
                    // 別名の import (`import renamed from`) を通った呼び出しは名前では当たらない。行き先からも数える
                    let mut calls: HashSet<EntityId> = matches.find().unwrap_or_default().into_iter().collect();
                    calls.extend(calls_targeting(call_t, e));
                    calls.into_iter().filter(|&c| active_call(call_t, c)).count()
                };
                if count != n {
                    return false;
                }
            }
            true
        });
    }
    // 「未使用候補」(callers:0 かつ namecalls:0) は **消す判断**に使われるので、call 表だけを根拠に
    // しない。定義以外に名前が 1 度でも字句として現れる物は落とす — parse できない DSL マクロや
    // 展開後に名前が合成される経路など、call 表に載らない使われ方をここで拾う (安全側に倒す)。
    // 候補は数十件なので、全名前を 1 本の regex に畳んで corpus を 1 回走査するだけで済む。
    let unused_query = want_reachable == Some(false) || (want_callers == Some(0) && want_namecalls == Some(0));
    if lexical && unused_query && !hits.is_empty() {
        let before = hits.len();
        let used = names_used_lexically(paths, sym_t, &hits, &dead_set);
        hits.retain(|e| !used.contains(&txt(sym_t.entity(*e).get("name"))));
        // TS は別の名前で import できるので、元の名前が字句に出ないことは未使用の根拠にならない
        if hits.iter().any(|&e| num(sym_t.entity(e).get("lang")) == LANG_TS)
            && let (Some(files), Some(exports)) = (db.get_table("file"), db.get_table("export"))
        {
            let imported = languages::Definitions::load(&files, sym_t, &exports, None).imported();
            hits.retain(|e| !imported.contains(e));
        }
        let dropped = before - hits.len();
        if dropped > 0 {
            applied.push(format!("lexical -{dropped}"));
            println!("# lexical check dropped {dropped} (the name appears outside its definition — comments/strings count too, to stay safe — or another TypeScript file imports it). Use `--no-lexical` to see them");
        }
    }
    // edge facet: 本体が X を呼ぶ sym だけ残す (grep には表現できない sym facet × call edge の AND)。
    for cn in &calls_filters {
        let callers: HashSet<EntityId> = call_t
            .where_eq("callee", cn.as_str())
            .find()
            .unwrap()
            .into_iter()
            .filter(|&c| active_call(call_t, c))
            .filter_map(|c| caller_of(call_t, c))
            .collect();
        hits.retain(|e| callers.contains(e));
    }
    for (forward, name) in &reach_filters {
        let defs = defs_of(sym_t, name, None);
        if defs.is_empty() {
            eprintln!("# ⚠ {} target \"{name}\" is not defined in the index → 0 results", if *forward { "reachable-from" } else { "reaches" });
        }
        let set: HashSet<EntityId> = if *forward {
            callee_closure(db, call_t, &defs)
        } else {
            caller_bfs(db, call_t, sym_t, &defs, true).0.into_iter().flatten().collect()
        };
        hits.retain(|e| set.contains(e));
    }
    let zero_query = want_callers == Some(0) || want_namecalls == Some(0) || want_reachable == Some(false);
    SearchHits { hits, applied, zero_query }
}

pub(crate) fn run_search_opt(db_path: &str, facets: &[String], limit: usize, with_sig: bool, lexical: bool) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);
    let SearchHits { hits, applied, zero_query } = search_hits(&db, &sym_t, &call_t, &paths, facets, lexical);
    println!("# {} symbols  [{}]", hits.len(), applied.join(" "));
    if zero_query {
        println!("# uncalled = within this index only. pub items may be called from other crates, trait impl methods dynamically (test:0 excludes #[test])");
        println!("# const / struct / enum have no call edges, so they are always 0 → combine with `kind:fn` / `kind:method`");
        if sym_t.where_eq("lang", LANG_TS).count().unwrap() + sym_t.where_eq("lang", LANG_SWIFT).count().unwrap() > 0 {
            println!("# TypeScript / Swift symbols are not judged by reachable:0 (Rust only) — 0 here does not mean \"no unused code\"");
        }
    }
    // name 等値で 0 件 = typo の可能性 → callers と同じ救済 (`def` の主な失敗はこれ)。
    // 他 facet で 0 になった場合は名前自体は在るので黙る (嘘の「無い」を出さない)。
    if hits.is_empty()
        && let Some(n) = facets.iter().find_map(|f| f.strip_prefix("name:"))
        && sym_t.where_eq("name", n).count().unwrap() == 0
    {
        suggest_similar(&sym_t, &paths, n);
    }
    print_syms(&sym_t, &paths, &hits, limit, with_sig);
}

/// `callers <name> [container]` — 精密 who-calls (名前解決した callee_sym の eid 逆引き)。
pub fn cmd_callers(args: &[String]) {
    let audit = args.iter().any(|s| s == "--audit");
    let rest = args.iter().filter(|s| *s != "--audit").cloned().collect::<Vec<_>>();
    let o = parse_opts(&rest);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning callers <name> [container] [crate:X] [path:S] [--audit] [--db P] [--limit N]");
        return;
    };
    run_callers(&o.db, name, &Narrow::parse(&o.pos[1..]), o.limit, audit);
}

/// 索引が説明できない単語一致を別枠に残す。行単位なので同じ名前が 1 行に
/// 複数あれば、片方が call でも省かない。文字列・コメントはグラフに流さない。
fn audit_callers(bare: &str, langs: &HashSet<u32>, paths: &Paths, covered: &HashSet<(EntityId, u32)>, limit: usize) {
    if bare.is_empty() { return; }
    let word = |c: char| c == '_' || c.is_alphanumeric();
    let left = if bare.starts_with(word) { r"\b" } else { "" };
    let right = if bare.ends_with(word) { r"\b" } else { "" };
    let Ok(re) = regex::Regex::new(&format!("{left}{}{right}", regex::escape(bare))) else {
        eprintln!("# audit skipped: search term too long");
        return;
    };
    let mut files: Vec<_> = paths.all().iter().filter(|(_, p)| {
        let lang = lang_of(Path::new(p));
        has_symbols(lang) && (langs.is_empty() || langs.contains(&lang))
    }).collect();
    files.sort_by_key(|(_, path)| *path);
    let mut unreadable = 0;
    let mut hits = 0;
    let mut review = 0;
    let mut rows = Vec::new();
    for (&file, path) in files {
        let Ok(src) = std::fs::read_to_string(path) else {
            unreadable += 1;
            continue;
        };
        if !src.contains(bare) { continue; }
        for (i, line) in src.lines().enumerate() {
            let mut matches = re.find_iter(line);
            if matches.next().is_none() { continue; }
            hits += 1;
            let ln = i as u32 + 1;
            if covered.contains(&(file, ln)) && matches.next().is_none() { continue; }
            review += 1;
            if rows.len() < limit {
                rows.push(format!("    {path}:{ln}\t[text] {}", trim_src(line)));
            }
        }
    }
    println!("# audit `{bare}`: {hits} matching source lines, {review} to review (includes declarations, comments and repeated names)");
    for row in rows { println!("{row}"); }
    if review > limit { println!("    {}", omitted(review, limit)); }
    if unreadable > 0 { println!("# audit incomplete: {unreadable} unreadable files"); }
}

pub(crate) fn run_callers(db_path: &str, name: &str, narrow: &Narrow, limit: usize, audit: bool) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);

    let defs = narrow.defs(&sym_t, &paths, name);
    // 修飾名で来た時は call 側 (callee は bare name) を bare で数える。
    let bare = split_qualified(name).0;
    // 候補や「別の同名定義」の集計にも、絞り込んだ定義の言語だけを使う。
    let mut langs: HashSet<_> = defs.iter().map(|&e| num(sym_t.entity(e).get("lang"))).collect();
    if let Some(lang) = narrow.lang { langs.insert(code_lang(lang)); }
    let mut name_matches = call_t.where_eq("callee", bare).find().unwrap();
    name_matches.retain(|&c| active_call(&call_t, c) && (langs.is_empty() || langs.contains(&num(call_t.entity(c).get("lang")))));
    // default import や改名つき re-export の呼び出しは、手元の名前で記録されている。
    if langs.contains(&LANG_TS) {
        let known: HashSet<EntityId> = name_matches.iter().copied().collect();
        name_matches.extend(defs.iter().flat_map(|&d| calls_targeting(&call_t, d)).filter(|c| !known.contains(c)));
    }
    let name_total = name_matches.len();
    let audit_text = || {
        if !audit { return; }
        let covered = name_matches.iter().filter(|_| !defs.is_empty()).map(|&c| {
            let e = call_t.entity(c);
            (ref_of(e.get("file")), num(e.get("line")))
        }).collect();
        audit_callers(bare, &langs, &paths, &covered, limit);
    };
    if defs.is_empty() {
        println!("# \"{name}\" is not defined in the index{}. Call sites with this name = {name_total} (external/unresolved)", narrow.describe());
        suggest_similar(&sym_t, &paths, name);
        audit_text();
        return;
    }

    // 同名定義が多いと caller を全部出すと冗長。container 指定が無く定義が複数なら
    // まず「定義ごとの精密 caller 数」の要約表だけ出して、絞り方を促す。
    if !narrow.is_set() && split_qualified(name).1.is_none() && defs.len() > 1 {
        let mut rows: Vec<(usize, EntityId)> = defs
            .iter()
            .map(|&d| (call_t.where_eq("callee_sym", Value::Ref(d)).count().unwrap(), d))
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.0)); // caller 数 降順
        let precise_sum: usize = rows.iter().map(|(n, _)| n).sum();
        println!("# \"{name}\" has {} same-named definitions. Confirmed callers per definition:", defs.len());
        for (n, d) in rows.iter().take(limit) {
            let er = sym_t.entity(*d);
            let ct = txt(er.get("container"));
            let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
            println!("  {n:>5}  {}::{name}  ({})  {path}:{}", if ct.is_empty() { FREE_FN.into() } else { ct }, txt(er.get("crate_")), num(er.get("line")));
        }
        let unresolved = name_total.saturating_sub(precise_sum);
        let top = sym_t.entity(rows[0].1);
        let hint = match txt(top.get("container")) {
            // 自由関数は container の代わりに印 + 定義の file で絞る (同じ file の `Type::name` と割れる)
            c if c.is_empty() => format!("- path:{}", paths.get(&ref_of(top.get("file"))).map(String::as_str).unwrap_or("?")),
            c => c,
        };
        println!("# narrow: `callers {name} <container>` (`-` = free fn) / `crate:<crate>` / `path:<part of path>` (e.g. `callers {name} {hint}`) — unresolved candidates are listed with positions too");
        if unresolved > 0 {
            println!("# {precise_sum} of {name_total} call sites with this name confirmed. The other {unresolved} are unresolved candidates (narrow to see positions).");
        }
        audit_text();
        return;
    }

    // callee ident をラベル整形するクロージャ (caller sym → "Container::name")。
    let caller_label = |c: EntityId| -> (String, u32, String) {
        let er = call_t.entity(c);
        let p = paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default();
        let ln = num(er.get("line"));
        // caller 未 set = 関数の外 (item 直下のマクロ引数など)。空欄で出すと読めないので明示。
        let cq = sym_qual(&sym_t, ref_of(er.get("caller")));
        (p, ln, cq)
    };

    let mut src = SrcLines::new(); // 呼び出し行の本文 (「どう呼ばれてるか」を read-back なしで)
    let rust_only = langs.len() == 1 && langs.contains(&LANG_RUST);
    let confidence = if rust_only { "never wrong" } else { "syntax-based, verify overloads and shadowing" };
    let mut precise_sum = 0usize;
    for &d in &defs {
        println!("{}", fmt_sym(&sym_t, &paths, d));
        let calls = call_t.where_eq("callee_sym", Value::Ref(d)).find().unwrap();
        precise_sum += calls.len();
        let mut rows: Vec<(String, u32, String)> = calls.iter().map(|&c| caller_label(c)).collect();
        rows.sort();
        println!("  ← {} confirmed callers ({confidence}):", rows.len());
        for (p, ln, cq) in rows.iter().take(limit) {
            println!("{}", append_src(format!("    {p}:{ln}\tin {cq}"), src.line(p, *ln)));
        }
        if rows.len() > limit {
            println!("    {}", omitted(rows.len(), limit));
        }
    }

    // ── 候補 (completeness backstop): 名前一致だが callee_sym 未 set (型推論待ち/cfg 非活性/
    //    外部同名)。確実集合の「見逃し」がここに全部いる = grep superset の未確認部分。これを
    //    出すことで Claude は「本当に全 caller を掴んだか」を grep に戻らず目視できる。
    // self を取らない定義 (自由関数 / 関連関数) にしか当たらないなら、`x.f()` 形の呼び出しは届かない (#16)。
    // 落とした分は件数で言う (「全 call site はどれかの欄にある」を崩さない)。
    let unreachable = |c: EntityId| is_method_syntax(&call_t, c) && defs.iter().all(|&d| takes_no_self(&sym_t, d));
    let unresolved_calls: Vec<EntityId> =
        name_matches.iter().copied().filter(|&c| {
            let ce = call_t.entity(c);
            !matches!(ce.get("callee_sym"), Some(Value::Ref(_)))
                && !matches!(ce.get("value_sym"), Some(Value::Ref(t)) if !defs.contains(&t))
        }).collect();
    let no_self_skipped = unresolved_calls.iter().filter(|&&c| unreachable(c)).count();
    let mut cand: Vec<(String, u32, String, u32)> = unresolved_calls
        .iter()
        .copied()
        .filter(|&c| !unreachable(c))
        .map(|c| {
            let (p, ln, cq) = caller_label(c);
            (p, ln, cq, num(call_t.entity(c).get("res")))
        })
        .collect();
    cand.sort();
    let other = name_total.saturating_sub(precise_sum).saturating_sub(cand.len()).saturating_sub(no_self_skipped);
    if !cand.is_empty() {
        println!(
            "  ⚠ {} unresolved candidates (name matches but unconfirmed — check these; value-ref means a possible callback):",
            cand.len()
        );
        for (p, ln, cq, res) in cand.iter().take(limit) {
            let base = format!("    {p}:{ln}\tin {cq}  [{}]", RES_NAMES.get(*res as usize).unwrap_or(&"?"));
            println!("{}", append_src(base, src.line(p, *ln)));
        }
        if cand.len() > limit {
            println!("    {}", omitted(cand.len(), limit));
        }
    }
    if no_self_skipped > 0 {
        println!("  ↳ {no_self_skipped} `x.{bare}()` calls left out — `{bare}` takes no self, so method syntax can't reach it");
    }
    // 別の同名 sym に確定した分も、行き先の定義ごとの件数を出す。件数だけだと「本当に全部か」を
    // grep で数え直すことになる (実 agent の A/B で kenning ありでも grep に戻った一番の理由)。
    if other > 0 {
        let mut to: HashMap<EntityId, usize> = HashMap::new();
        for &c in &name_matches {
            let ce = call_t.entity(c);
            if let Some(Value::Ref(e)) = ce.get("callee_sym").or_else(|| ce.get("value_sym"))
                && !defs.contains(&e)
            {
                *to.entry(e).or_default() += 1;
            }
        }
        let mut to: Vec<(usize, EntityId)> = to.into_iter().map(|(e, n)| (n, e)).collect();
        to.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        println!("  ↳ {other} resolved to another same-named symbol (per target; positions via `callers <its qualified name>`):");
        for (n, e) in to.iter().take(limit) {
            let er = sym_t.entity(*e);
            let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
            println!("    {n:>5}  {}  {path}:{}", sym_qual(&sym_t, *e), num(er.get("line")));
        }
        if to.len() > limit {
            println!("    … (+{} definitions omitted)", to.len() - limit);
        }
    }
    if !rust_only {
        println!("# {name_total} indexed calls/refs named `{bare}`: {precise_sum} confirmed, {} candidates, {other} resolved elsewhere", cand.len());
        audit_text();
        return;
    }
    let (skipped, buckets) = if no_self_skipped > 0 { (format!(" + {no_self_skipped} method-syntax (can't reach it)"), 4) } else { (String::new(), 3) };
    println!(
        "# {name_total} call sites named `{bare}` = {precise_sum} confirmed + {} unresolved candidates + {other} resolved to another same-named symbol{skipped} — every call site of `{bare}` is in one of these {buckets} (no need to re-count with grep)",
        cand.len()
    );
    // 0 件で終わる trait 実装 method は「使われていない」ではなく **trait 経由で呼ばれる** だけ。
    // 何も言わずに 0 を返すと、呼び出し側を grep で探し回るか、消してよいと誤読される
    // (enchudb では 17 method がこの形)。
    if name_total == 0 && other == 0 {
        for &d in &defs {
            if num(sym_t.entity(d).get("trait_impl")) != 1 {
                continue;
            }
            let ct = txt(sym_t.entity(d).get("container"));
            let traits = traits_implemented_at(&db, &sym_t, d);
            let list = if traits.is_empty() { "?".to_string() } else { traits.join(" / ") };
            println!("# {ct}::{bare} is a trait impl → called through the trait, so the name does not appear at call sites (0 ≠ unused).");
            println!("# traits this file implements for {ct}: {list}");
            match traits.first() {
                Some(t) => println!("# next: `callers {bare}` (all same-named methods) / `impls {t}` (sibling impls)"),
                None => println!("# next: `callers {bare}` (all same-named methods)"),
            }
            break;
        }
    }
    audit_text();
}

/// `def` が属する impl block の trait 名 (同 file・同 型 の impl edge から引く)。
/// 行範囲は持っていないので file + type_name の一致まで。複数あれば全部返す (嘘をつかない)。
pub(crate) fn traits_implemented_at(db: &Database, sym_t: &Table, def: EntityId) -> Vec<String> {
    let Some(impl_t) = db.get_table("impl") else { return Vec::new() };
    let er = sym_t.entity(def);
    let (file, ct) = (ref_of(er.get("file")), txt(er.get("container")));
    let mut v: Vec<String> = impl_t
        .where_eq("type_name", ct.as_str())
        .find()
        .unwrap_or_default()
        .into_iter()
        .filter(|&e| ref_of(impl_t.entity(e).get("file")) == file)
        .map(|e| txt(impl_t.entity(e).get("trait_name")))
        .filter(|t| !t.is_empty())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// `edges` — 解決済み call edge をファイル間で集計して一括出力。
/// 行形式: `caller_path<TAB>callee_path<TAB>count`（cross-file のみ、path 昇順、stdout 純 TSV）。
/// モジュール/パッケージ単位の依存グラフを外部ツール (可視化 GUI 等) が組むための素材で、
/// per-symbol の callers/callees と違い repo 全体を 1 回で吐く。
pub fn cmd_edges(args: &[String]) {
    let o = parse_opts(args);
    run_edges(&o.db);
}

pub(crate) fn run_edges(db_path: &str) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);

    // callee 側は「定義があるファイル」= sym.file を引く
    let mut sym_file: HashMap<EntityId, EntityId> = HashMap::new();
    for e in sym_t.all().find().unwrap() {
        sym_file.insert(e, ref_of(sym_t.entity(e).get("file")));
    }

    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    let mut total = 0usize;
    for c in call_t.all().find().unwrap() {
        let er = call_t.entity(c);
        // callee_sym 未 set = 外部 crate / 未解決 → 依存グラフの素材にならないので除外
        let Some(Value::Ref(target)) = er.get("callee_sym") else { continue };
        let from_f = ref_of(er.get("file"));
        let Some(&to_f) = sym_file.get(&target) else { continue };
        if from_f == to_f {
            continue; // 同一ファイル内呼び出しはファイル間依存ではない
        }
        let (Some(fp), Some(tp)) = (paths.get(&from_f), paths.get(&to_f)) else { continue };
        *counts.entry((fp.clone(), tp.clone())).or_default() += 1;
        total += 1;
    }

    let mut rows: Vec<((String, String), usize)> = counts.into_iter().collect();
    rows.sort();
    for ((f, t), n) in &rows {
        println!("{f}\t{t}\t{n}");
    }
    eprintln!("# {} file-pair edges ({total} resolved cross-file calls)", rows.len());
}

/// `callees <name> [container] [crate:X] [path:S]` — X が呼ぶ先 (outgoing calls、`callers` の鏡)。
/// rust-analyzer の callHierarchy/outgoingCalls 相当。「この fn は何に依存するか」。
pub fn cmd_callees(args: &[String]) {
    let o = parse_opts(args);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning callees <name> [container] [crate:X] [path:S] [--db P] [--limit N]");
        return;
    };
    run_callees(&o.db, name, &Narrow::parse(&o.pos[1..]), o.limit);
}

pub(crate) fn run_callees(db_path: &str, name: &str, narrow: &Narrow, limit: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);
    let defs = narrow.defs(&sym_t, &paths, name);
    if defs.is_empty() {
        println!("# \"{name}\" is not defined in the index{}.", narrow.describe());
        suggest_similar(&sym_t, &paths, name);
        return;
    }
    if defs.len() > 1 {
        // 同名を混ぜて読まれないよう、定義ごとに分けて出すことを先に言う。
        println!("# \"{name}\"{} has {} same-named definitions — listed per definition (narrow with container (`-` = free fn) / crate:X / path:S)", narrow.describe(), defs.len());
    }
    for &d in &defs {
        println!("{}", fmt_sym(&sym_t, &paths, d));
        let CalleeCounts { resolved, external, values } = callee_counts(&call_t, &sym_t, d);
        let mut rows: Vec<(String, u32, EntityId, usize)> = resolved
            .iter()
            .map(|(&t, &n)| {
                let er = sym_t.entity(t);
                (paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default(), num(er.get("line")), t, n)
            })
            .collect();
        rows.sort();
        println!("  → {} confirmed callees (workspace definitions; path:line = definition):", rows.len());
        for (p, ln, t, n) in rows.iter().take(limit) {
            println!("    {p}:{ln}\t→ {}  (×{n})", sym_qual(&sym_t, *t));
        }
        if rows.len() > limit {
            println!("    {}", omitted(rows.len(), limit));
        }
        print_values(&values, limit);
        print_external(&external, 12);
    }
}

#[derive(Default)]
pub(crate) struct CalleeCounts {
    pub(crate) resolved: HashMap<EntityId, usize>,
    pub(crate) external: HashMap<String, usize>,
    pub(crate) values: HashMap<String, usize>,
}

pub(crate) fn callee_counts(call_t: &Table, sym_t: &Table, d: EntityId) -> CalleeCounts {
    let mut out = CalleeCounts::default();
    for c in call_t.where_eq("caller", Value::Ref(d)).find().unwrap() {
        let ce = call_t.entity(c);
        if let Some(Value::Ref(t)) = ce.get("callee_sym") {
            *out.resolved.entry(t).or_default() += 1;
        } else if num(ce.get("res")) == R_VALUE && num(ce.get("lang")) != LANG_RUST {
            let name = match ce.get("value_sym") {
                Some(Value::Ref(t)) => sym_qual(sym_t, t),
                _ => txt(ce.get("callee")),
            };
            *out.values.entry(name).or_default() += 1;
        } else if active_call(call_t, c) {
            *out.external.entry(txt(ce.get("callee"))).or_default() += 1;
        }
    }
    out
}

pub(crate) fn print_values(values: &HashMap<String, usize>, limit: usize) {
    print_named_counts(values, limit, "value refs (possible callbacks)");
}

pub(crate) fn print_external(external: &HashMap<String, usize>, limit: usize) {
    print_named_counts(external, limit, "external/unresolved (std/deps/type inference pending)");
}

fn print_named_counts(external: &HashMap<String, usize>, limit: usize, label: &str) {
    if !external.is_empty() {
        let mut ext: Vec<(&String, &usize)> = external.iter().collect();
        ext.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0))); // 呼び回数 降順
        let shown: Vec<String> = ext.iter().take(limit).map(|(n, c)| format!("{n}(×{c})")).collect();
        println!(
            "  → {} {label}: {}{}",
            external.len(), shown.join(", "), if external.len() > limit { " …" } else { "" }
        );
    }
}

/// `impls <name>` — go-to-implementation。name が trait なら実装型、型なら実装 trait を出す。
pub fn cmd_impls(args: &[String]) {
    let o = parse_opts(args);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning impls <trait|type> [--db P] [--limit N]");
        return;
    };
    run_impls(&o.db, name, o.limit);
}

pub(crate) fn run_impls(db_path: &str, name: &str, limit: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let Some(impl_t) = db.get_table("impl") else {
        println!("# no impl data (old index). Rebuild with `kenning index <dir>`.");
        return;
    };
    let paths = file_paths(&file_t);
    // path:line<TAB>相手名 で列挙するヘルパ (col = 出す相手の列名)。
    let dump = |eids: &[EntityId], col: &str| {
        let mut rows: Vec<(String, u32, String)> = eids
            .iter()
            .map(|&e| {
                let er = impl_t.entity(e);
                (paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default(), num(er.get("line")), txt(er.get(col)))
            })
            .collect();
        rows.sort();
        for (p, ln, n) in rows.iter().take(limit) {
            println!("  {p}:{ln}\t{n}");
        }
        if rows.len() > limit {
            println!("  {}", omitted(rows.len(), limit));
        }
    };
    let as_trait = impl_t.where_eq("trait_name", name).find().unwrap();
    let as_type = impl_t.where_eq("type_name", name).find().unwrap();
    if as_trait.is_empty() && as_type.is_empty() {
        // 「名前自体が無い」と「型は在るが trait 実装が無い (inherent impl だけ)」は別物。
        // 混ぜると、実在する型を調べに来た Claude が grep に戻る。
        let sym_t = db.get_table("sym").unwrap();
        let defs = sym_t.where_eq("name", name).find().unwrap();
        if defs.is_empty() {
            println!("# \"{name}\" is not defined in the index.");
            suggest_similar(&sym_t, &paths, name);
        } else {
            println!("# \"{name}\" is defined but has no trait impls (inherent impls only, or impls are external / cfg-disabled).");
            println!("{}", fmt_sym(&sym_t, &paths, defs[0]));
            println!("# methods: `search container:{name}`; usage: `callers {name}` / `refs {name}`.");
        }
        return;
    }
    if !as_trait.is_empty() {
        println!("# types implementing trait \"{name}\" ({}):", as_trait.len());
        dump(&as_trait, "type_name");
    }
    if !as_type.is_empty() {
        println!("# traits implemented by type \"{name}\" ({}):", as_type.len());
        dump(&as_type, "trait_name");
    }
}

/// `text <term>... [-e] [--and] [--files] [path:S]` — 全文検索 (コメント/文字列も) + **enclosing symbol 注釈**。
/// grep superset with structure: どの関数の中のヒットかが 1 行で分かる = 追い Read を 1 個消す。
/// 検索対象は index 済みファイル (live に読む = 常に最新)。大小無視。
/// 複数語は既定 OR (`grep -E "a|b"`)、`--and` で全語を含む行だけ (`grep X | grep Y` の代わり)、
/// `-e` で各語を正規表現として扱う (`grep -E` 相当)、`--files` で file 別件数だけ (`rg -c` の代わり
/// = 広い語の triage)、`path:<substr>` で対象ファイルを絞る (`rg <pat> <dir>`)。
/// これらが無いと Claude が grep に戻る。末尾に `# N 件 / M files` を必ず出す。
pub fn cmd_text(args: &[String]) {
    let has = |f: &str| args.iter().any(|a| a == f);
    let (regex, and, files_only) = (has("-e") || has("--regex"), has("--and"), has("--files"));
    let flags = ["-e", "--regex", "--and", "--files"];
    let rest: Vec<String> = args.iter().filter(|a| !flags.contains(&a.as_str())).cloned().collect();
    let o = parse_opts(&rest);
    let lang_filter = o.pos.iter().find_map(|a| a.strip_prefix("lang:")).map(code_lang);
    let (path_fs, terms): (Vec<&String>, Vec<&String>) = o.pos.iter().filter(|a| !a.starts_with("lang:")).partition(|a| a.starts_with("path:"));
    let path_fs: Vec<&str> = path_fs.iter().map(|a| &a["path:".len()..]).filter(|f| !f.is_empty()).collect();
    let terms: Vec<String> = terms.into_iter().cloned().collect();
    if terms.is_empty() {
        eprintln!("usage: kenning text <term>... [-e] [--and] [--files] [path:<substr>] [--db P] [--limit N]");
        eprintln!("  several terms = OR by default; --and = lines with every term. -e = regex (case-insensitive; (?-i)Foo to match case).");
        eprintln!("  --files = per-file counts only (to triage a wide term). path: narrows files (several = OR)");
        return;
    }
    let needle = terms.join(if and { " & " } else { " | " });
    let Some(m) = TextMatcher::new(&terms, regex, and) else { return };
    let Some(db) = open_ro(&o.db) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();

    // file eid → その file の sym (line 昇順、end_line 付き)。enclosing = hit 行を [line, end_line] に含む
    // 一番内側 (= 含むもののうち最後に始まった) 定義。どれにも入らない行 (item 直下のマクロ `thread_local! {}`
    // / `impl X {` の行 / 属性) は所属なし — 前は「hit 行以前で最後の定義」の近似で、直前の関数の中と出ていた。
    // end_line の無い sym (num = u32::MAX) は後ろ全部を含む = 前の近似と同じに倒れる。
    let mut syms_by_file: HashMap<EntityId, Vec<(u32, u32, EntityId)>> = HashMap::new();
    for s in sym_t.all().find().unwrap() {
        let er = sym_t.entity(s);
        syms_by_file.entry(ref_of(er.get("file"))).or_default().push((num(er.get("line")), num(er.get("end_line")), s));
    }
    for v in syms_by_file.values_mut() {
        v.sort();
    }

    let mut files: Vec<(String, EntityId, u32)> = file_t
        .all()
        .find()
        .unwrap()
        .into_iter()
        .map(|e| {
            let er = file_t.entity(e);
            (txt(er.get("path")), e, num(er.get("lang")))
        })
        .filter(|(_, _, l)| lang_filter.is_none_or(|wanted| wanted == *l))
        .filter(|(p, _, _)| path_fs.is_empty() || path_fs.iter().any(|f| p.contains(f)))
        .collect();
    files.sort();
    let mut shown = 0usize;
    let mut total = 0usize;
    let mut n_files = 0usize;
    let mut per_file: Vec<(usize, String)> = Vec::new(); // --files 用 (件数, path)
    // 読みが支配的 (tokio 770 files で逐次 11ms) なので thread で撒き、hit した file の本文だけ持ち帰る。
    // 注釈と出力は main thread で path 順 (決定的)。
    let srcs = par_map(&files, |(path, _, _)| std::fs::read_to_string(path).ok().filter(|s| m.hit(s)));
    for ((path, fe, lang), src) in files.iter().zip(srcs) {
        let Some(src) = src else { continue }; // 読めない or file 単位で不一致
        // --files: 行注釈も本文整形も要らないので、数えて次の file へ (広い語ほど効く)。
        if files_only {
            let n = src.lines().filter(|l| m.hit(l)).count();
            if n > 0 {
                n_files += 1;
                total += n;
                per_file.push((n, path.clone()));
            }
            continue;
        }
        // file 単位の hit は AND だと「全語がどこかに在る」= 行 AND の必要条件でしかないので、
        // 実際に行が当たった file だけ数える (足切り通過数を files に出すと嘘になる)。
        let mut file_hits = 0usize;
        let syms = syms_by_file.get(fe);
        // 定義を持たない形式は本文から container を作る (見出し階層 / [table] / キーパス)。
        let containers = if has_symbols(*lang) { Vec::new() } else { text_containers(*lang, &src) };
        for (i, line) in src.lines().enumerate() {
            if !m.hit(line) {
                continue;
            }
            total += 1;
            file_hits += 1;
            if shown >= o.limit {
                continue; // 件数は数え続ける
            }
            shown += 1;
            let ln = (i + 1) as u32;
            let text = line.trim();
            // enclosing symbol: hit 行を範囲に含む一番内側の定義。`///` は次の定義の doc、
            // `//!` はモジュール doc (どの item のものでもない)。
            let is_mod_doc = *lang == LANG_RUST && text.starts_with("//!");
            let is_doc = text.starts_with("///");
            let encl = if !has_symbols(*lang) {
                let idx = containers.partition_point(|(l, _)| *l <= ln);
                (idx > 0).then(|| (containers[idx - 1].1.clone(), "in"))
            } else if is_mod_doc {
                None
            } else {
                syms.and_then(|v| {
                    let idx = v.partition_point(|(l, _, _)| *l <= ln);
                    if is_doc {
                        v.get(idx).map(|&(_, _, e)| (e, "doc of"))
                    } else {
                        v[..idx].iter().rev().find(|(_, end, _)| *end >= ln).map(|&(_, _, e)| (e, "in"))
                    }
                })
                .map(|(e, rel)| (sym_qual(&sym_t, e), rel))
                .filter(|(q, _)| !q.is_empty())
            };
            let text: String = if text.chars().count() > 120 { text.chars().take(120).collect::<String>() + "…" } else { text.to_string() };
            match encl {
                Some((q, rel)) => println!("{path}:{ln}\t{text}\t({rel} {q})"),
                None if is_mod_doc => println!("{path}:{ln}\t{text}\t(module doc)"),
                None => println!("{path}:{ln}\t{text}"),
            }
        }
        n_files += usize::from(file_hits > 0);
    }
    if files_only {
        // 件数降順 → path 昇順。`rg -c` と違い「どの file を先に読むか」が 1 目で決まる順序。
        per_file.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        shown = per_file.len().min(o.limit);
        for (n, p) in per_file.iter().take(o.limit) {
            println!("{p}\t{n} hits");
        }
    }
    let scope = if path_fs.is_empty() { String::new() } else { format!(" (path: {}, {} files)", path_fs.join(" | "), files.len()) };
    if files_only {
        if total == 0 {
            println!("# \"{needle}\" not found in indexed files{scope}");
        } else {
            let more = if per_file.len() > shown { format!(" — showing {shown} files, all with `--limit {}`", per_file.len()) } else { String::new() };
            println!("# {total} hits / {} files{scope}{more} — for lines, re-run narrowed with path: / `read <path>:<line>`", per_file.len());
        }
    } else if total == 0 {
        println!("# \"{needle}\" not found in indexed files{scope} (.rs + all text files; binary, >1MiB and gitignored files are excluded)");
    } else if total > shown {
        println!("# {total} hits / {n_files} files{scope} — showing {shown}, all with `--limit {total}`");
    } else {
        println!("# {total} hits / {n_files} files{scope}");
    }
}

/// `text` の一致判定: 語は `regex::escape`、`-e` なら各語をそのまま正規表現として扱う。
/// 既定 (OR) は全語を 1 本の regex に畳む (語ごとに全 file を舐めるより速い: tokio 770 files で
/// 20ms → 10ms 台)。`--and` は語ごとに regex を持ち、全部当たった時だけ hit (`grep X | grep Y` の
/// 代わり — 畳めないので語数分の走査になる)。大小無視は `(?i)` 相当、`-e` 側は `(?-i)` で打ち消せる。
/// どちらの mode も判定は「全要素が当たるか」= OR は要素 1 個なので同じ式で書ける。
pub(crate) struct TextMatcher(pub(crate) Vec<regex::Regex>);

impl TextMatcher {
    pub(crate) fn new(terms: &[String], regex: bool, and: bool) -> Option<TextMatcher> {
        let pat = |t: &String| if regex { format!("(?:{t})") } else { regex::escape(t) };
        let pats: Vec<String> = if and { terms.iter().map(pat).collect() } else { vec![terms.iter().map(pat).collect::<Vec<_>>().join("|")] };
        let mut res = Vec::with_capacity(pats.len());
        for p in &pats {
            match regex::RegexBuilder::new(p).case_insensitive(true).build() {
                Ok(re) => res.push(re),
                Err(e) => {
                    println!("# invalid regex: {}: {e}", terms.join(" | "));
                    return None;
                }
            }
        }
        Some(TextMatcher(res))
    }
    /// 文字列 (行でもファイル全体でも) が条件を満たすか。OR は畳んだ 1 本、AND は全語。
    /// file 全体に対する hit は AND でも「全語がその file のどこかに在る」= 行 AND の必要条件なので
    /// 前段の足切りとして正しい (行側で本当の AND を取る)。
    pub(crate) fn hit(&self, s: &str) -> bool {
        self.0.iter().all(|r| r.is_match(s))
    }
}

/// 行から行コメント (`//` 以降) と文字列リテラルの中身を落とす (簡易 — ブロックコメントや
/// raw string の複雑形は完全ではないが、doc コメントの誤検出を消すには十分)。
pub(crate) fn strip_comment_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let (mut in_str, mut esc, mut prev) = (false, false, '\0');
    for c in line.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            out.push(' ');
            prev = c;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(' ');
            prev = c;
            continue;
        }
        if c == '/' && prev == '/' {
            out.pop(); // 直前の '/' も落として行末まで打ち切り
            break;
        }
        out.push(c);
        prev = c;
    }
    out
}

/// 候補 sym の名前が **定義以外の場所に字句として現れるか** を 1 パスで判定する。
/// 返り値 = 「現れた = まだ使われている可能性がある」名前の集合。
/// 定義そのものの行は数えない (定義数だけ差し引く。同じ行に 2 度出る形は「使用あり」に倒す = 安全側)。
pub(crate) fn names_used_lexically(
    paths: &Paths,
    sym_t: &Table,
    hits: &[EntityId],
    dead: &HashSet<EntityId>, // 既に dead と判定済みの定義。その本体の中の出現は「使用」に数えない
) -> HashSet<String> {
    let mut names: Vec<String> = hits.iter().map(|&e| txt(sym_t.entity(e).get("name"))).filter(|n| !n.is_empty()).collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        return HashSet::new();
    }

    let pat = format!(r"\b(?:{})\b", names.iter().map(|n| regex::escape(n)).collect::<Vec<_>>().join("|"));
    let Ok(re) = regex::RegexBuilder::new(&pat).build() else { return HashSet::new() };
    // dead と判定済みの定義の行範囲 (file path → [(start, end)])。ここでの出現は
    // 「死んだコードの中で呼ばれているだけ」なので生存の根拠にしない
    // (これが無いと、dead な関数からしか呼ばれない関数を取り逃す — enchudb の `gallop_ge` が実例)。
    // 除外する行範囲 = 候補自身の定義本体 ∪ dead 判定済みの定義本体。
    // 前者は「自分の定義に自分の名前が出るのは当たり前」、後者は「死んだコードの中の呼び出しは
    // 生存の根拠にならない」(enchudb の `gallop_ge` が実例)。これで残った出現は全部「外からの使用」。
    let mut dead_ranges: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
    for &d in hits.iter().chain(dead.iter()) {
        let er = sym_t.entity(d);
        let Some(p) = paths.get(&ref_of(er.get("file"))) else { continue };
        let (s0, e0) = (num(er.get("line")), num(er.get("end_line")));
        dead_ranges.entry(p.clone()).or_default().push((s0, e0.max(s0)));
    }
    let files: Vec<String> = paths.all().values().cloned().collect();
    let counted = par_map(&files, |p| {
        let Ok(src) = std::fs::read_to_string(p) else { return HashMap::new() };
        let ranges = dead_ranges.get(p);
        let mut local: HashMap<String, usize> = HashMap::new();
        for (i, raw_line) in src.lines().enumerate() {
            let ln = i as u32 + 1;
            if ranges.is_some_and(|rs| rs.iter().any(|(s, e)| ln >= *s && ln <= *e)) {
                continue; // dead な定義の本体
            }
            // コメントと文字列リテラルは **使用の証拠にしない**。doc コメントは API 名を普通に挙げるので、
            // 数えると本当に dead な物が毎回生き残る (enchudb の `Engine::vocab` が実例)。
            let line = &strip_comment_and_strings(raw_line);
            for m in re.find_iter(line) {
                // `self.vocab` のような **同名フィールドへのアクセス** を method 呼び出しと取り違えない。
                // (enchudb の `Engine::vocab` は本当に dead なのに、field `self.vocab` が 260 箇所
                //  出るせいで「使用中」に見えていた)。`.name(` と `.name` を区別する。
                // 「使用」と数えないのは **束縛・宣言の形**。同名の field / 局所変数は珍しくない
                // (enchudb の `Engine::vocab` は field `vocab: Vocabulary` と local `let vocab = …` の
                //  せいで「使用中」に見えていた)。呼び出し `name(` / `.name(` と、値参照は残す。
                let head = &line[..m.start()];
                let before = head.chars().next_back();
                let rest = line[m.end()..].trim_start();
                let after = rest.chars().next();
                let is_field_access = before == Some('.') && after != Some('(');
                let is_binding = after == Some(':') && !rest.starts_with("::");
                let is_let = head.trim_end().ends_with("let") || head.trim_end().ends_with("mut");
                if is_field_access || is_binding || is_let {
                    continue;
                }
                *local.entry(m.as_str().to_string()).or_default() += 1;
            }
        }
        local
    });
    let mut seen: HashMap<String, usize> = HashMap::new();
    for local in counted {
        for (k, v) in local {
            *seen.entry(k).or_default() += v;
        }
    }
    // 定義本体の外に 1 度でも出れば「使われている可能性あり」= 候補から外す (安全側)。
    seen.into_iter().filter(|(_, c)| *c > 0).map(|(n, _)| n).collect()
}

/// `outline <path|dir>` — ファイルの symbol 一覧。Read せず構造を掴む (path は末尾一致でも可)。
/// dir なら配下の index 済み file を symbol 数 / 行数付きで列挙 (crate の地図。`ls -R` + wc の代わり)。
pub fn cmd_outline(args: &[String]) {
    let o = parse_opts(args);
    let Some(path_arg) = o.pos.first() else {
        eprintln!("usage: kenning outline <path|dir> [--db P]");
        return;
    };
    run_outline(&o.db, path_arg, o.limit);
}

/// outline の本体 (`read <path>` からも使う)。
pub(crate) fn run_outline(db_path: &str, path_arg: &str, limit: usize) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let paths = file_paths(&file_t);

    let Some(fe) = find_file(&file_t, &paths, path_arg) else {
        outline_dir(&file_t, &sym_t, &paths, path_arg, limit);
        return;
    };
    let path = paths.get(&fe).map(String::as_str).unwrap_or("?");
    // ドキュメントは見出し構造 (md の # 階層 / toml の [table] / yaml のキーパス) を出す。`read <file>#<見出し>` の目次。
    if !has_symbols(num(file_t.entity(fe).get("lang"))) {
        let Ok(src) = std::fs::read_to_string(path) else {
            eprintln!("# cannot read source: {path}");
            return;
        };
        let containers = text_containers(num(file_t.entity(fe).get("lang")), &src);
        println!("# {path} : {} sections", containers.len());
        for (l, c) in containers.iter().take(limit) {
            println!("{path}:{l}\t{c}");
        }
        if containers.len() > limit {
            println!("{}", omitted(containers.len(), limit));
        }
        return;
    }
    let syms = sym_t.all().where_ref("file", fe).find().unwrap();
    println!("# {path} : {} symbols", syms.len());
    print_syms(&sym_t, &paths, &syms, limit, true);
}

/// `outline <dir>` — 配下の index 済み file を `path<TAB>N symbols / L loc` で列挙。相対 (`src`、
/// `crates/foo`) は path 中の `/<dir>/` 一致、絶対は前方一致。`.` / `..` / `./x` は cwd 基準で
/// 解決してから絶対前方一致 (`outline .` = repo の地図)。無ければ file not found。
pub(crate) fn outline_dir(file_t: &Table, sym_t: &Table, paths: &Paths, dir_arg: &str, limit: usize) {
    let pref = dir_arg.trim_end_matches('/');
    let (abs, inner) = (format!("{pref}/"), format!("/{pref}/"));
    // cwd 基準の実 dir (`.` を含む) は canonicalize して絶対 prefix にする。index の path は絶対なので
    // これが無いと `.` は永久に当たらない。
    let canon = std::fs::canonicalize(if pref.is_empty() { "." } else { pref })
        .ok()
        .filter(|c| c.is_dir())
        .map(|c| format!("{}/", c.to_string_lossy()));
    let mut files: Vec<(&String, EntityId)> = paths
        .all()
        .iter()
        .filter(|(_, p)| {
            canon.as_deref().is_some_and(|c| p.starts_with(c)) || (!pref.is_empty() && (p.starts_with(&abs) || p.contains(&inner)))
        })
        .map(|(e, p)| (p, *e))
        .collect();
    if files.is_empty() {
        eprintln!("# file not found: {dir_arg}");
        return;
    }
    // 表示名: `.` のような cwd 相対は解決後の絶対 dir を出す (どこを数えたか曖昧にしない)。
    let pref = match canon.as_deref() {
        Some(c) if pref.is_empty() || pref.starts_with('.') => c.trim_end_matches('/').to_string(),
        _ => pref.to_string(),
    };
    files.sort();
    let mut n_syms: HashMap<EntityId, usize> = HashMap::new();
    for s in sym_t.all().find().unwrap() {
        *n_syms.entry(ref_of(sym_t.entity(s).get("file"))).or_default() += 1;
    }
    println!("# {pref} : {} files (details: outline <path>)", files.len());
    for (p, e) in files.iter().take(limit) {
        let er = file_t.entity(*e);
        let loc = num(er.get("loc"));
        match n_syms.get(e) {
            Some(n) if has_symbols(num(er.get("lang"))) => println!("{p}\t{n} symbols / {loc} loc"),
            _ => println!("{p}\t{loc} loc"),
        }
    }
    if files.len() > limit {
        println!("{}", omitted(files.len(), limit));
    }
}

/// `stats` — index の規模と名前解決率。
pub fn cmd_stats(args: &[String]) {
    let o = parse_opts(args);
    let Some(db) = open_ro(&o.db) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let n_call = call_t.all().count().unwrap() - call_t.where_eq("res", R_PENDING_VALUE).count().unwrap();
    // file 表には非 Rust テキストも載る。合算だけ出すと「Rust の規模」に見えてしまうので分けて出す。
    let n_rust = file_t.where_eq("lang", LANG_RUST).count().unwrap();
    let n_ts = file_t.where_eq("lang", LANG_TS).count().unwrap();
    let n_swift = file_t.where_eq("lang", LANG_SWIFT).count().unwrap();
    let total_files = file_t.all().count().unwrap();
    let n_text = total_files - n_rust - n_ts - n_swift;
    let extra = if n_ts + n_swift > 0 { format!(" + {n_ts} typescript + {n_swift} swift") } else { String::new() };
    println!(
        "index: {} files ({} rust{extra} + {} text) / {} symbols / {} call-sites",
        total_files,
        n_rust,
        n_text,
        sym_t.all().count().unwrap(),
        n_call
    );
    // 枠使用率: with_capacity は create 時固定なので、満杯に近い table を可視化 (満杯は拒否 → 再 index)。
    let usage: Vec<String> = ["file", "sym", "call", "ref", "impl", "extref"]
        .iter()
        .filter_map(|t| db.table_eid_usage(t).map(|u| format!("{t} {}%", u.allocated as u64 * 100 / u.capacity.max(1) as u64)))
        .collect();
    println!("capacity: {} ({} eids left)", usage.join(" "), db.remaining_eid_capacity());
    // disk の内訳: vocab 索引 (hash) は予約全域に slot が散るので、予約 ≒ 実消費になる (#15)。
    let vocab = db.engine().vocab_orphan_stats().vocab_total;
    let vix = Path::new(&o.db).join(VOCAB_INDEX_SEG);
    let vix_slots = std::fs::metadata(&vix).map(|m| m.len() / VOCAB_SLOT_BYTES).unwrap_or(0);
    println!(
        "disk: {:.1} MB real (vocab index {:.1} MB) / vocab {vocab} terms (index {vix_slots} slots = {:.1}% full)",
        real_bytes(Path::new(&o.db)) as f64 / 1_048_576.0,
        real_bytes(&vix) as f64 / 1_048_576.0,
        pct_of(vocab as usize, vix_slots as usize)
    );
    // bake の有無は **精度そのもの**なのに、今までは capacity 行の `ref x%` から読むしかなかった。
    // (再 index で SCIP が落ちても気付けず、impact が静かに縮む事故が起きる)
    let n_ref = db.get_table("ref").map(|t| t.all().count().unwrap_or(0)).unwrap_or(0);
    if n_ts + n_swift > 0 {
        println!("TypeScript / Swift: tree-sitter syntax only, no compiler type information");
    }
    match (scip_stale_files(&db), n_ref) {
        _ if n_rust == 0 => println!("bake: not applicable (Rust only)"),
        (Some(u), n) if u >= SCIP_STALE_FILES => println!("bake: done ({n} refs) but {u} files changed since → re-run `kenning bake`"),
        (Some(_), n) => println!("bake: done ({n} refs) = Rust refs / callers at rust-analyzer precision"),
        (None, _) => println!("bake: none = Rust syn layer only (fewer confirmed edges). `kenning bake` for precision"),
    }
    // 解決率は **外部呼び出しを分母から外して**出す。std / 依存 crate への呼び出しは index に
    // 定義が無く構造的に解決不能で、混ぜると「率が低い = 精度が低い」に読めてしまうため
    // (実際に測れるのは corpus の外部依存率)。精度は repo 内呼び出しの確定率の方。
    // `stats path:<substr>` — repo の一部だけの確定率 (どこなら確定を信じてよいかが分かる)。
    let filter = o.pos.iter().find_map(|a| a.strip_prefix("path:").filter(|s| !s.is_empty()));
    let rs = match filter {
        Some(needle) => ResolveStats::of_path(&call_t, file_paths(&file_t).all(), needle),
        None => ResolveStats::of(&call_t),
    };
    if let Some(needle) = filter {
        println!("(narrowed to path:{needle}: {} call-sites)", rs.total);
    }
    print!("resolve:");
    for (r, nm) in RES_NAMES.iter().enumerate() {
        print!(" {nm}={}", rs.counts[r]);
    }
    println!();
    println!(
        "  {} in-repo call sites (excluding {} external/std): {:.1}% confirmed — {} unconfirmed: unknown receiver {} / same-named {} / passed as value {} / macro {} / unresolved {}",
        rs.local(),
        rs.n(R_EXTERNAL),
        rs.local_pct(),
        rs.local() - rs.confirmed(),
        rs.n(R_METHOD),
        rs.n(R_AMBIG),
        rs.n(R_VALUE),
        rs.n(R_MACRO),
        rs.n(R_UNRESOLVED),
    );

    // crate 別の symbol 数 (新しい repo での当たり付け = どこにコードの重心があるか)。
    let mut set = std::collections::BTreeSet::new();
    for e in file_t.all().find().unwrap() {
        set.insert(txt(file_t.entity(e).get("crate_")));
    }
    let mut rows: Vec<(usize, String)> = set
        .into_iter()
        .map(|c| (sym_t.where_eq("crate_", c.as_str()).count().unwrap(), c))
        .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    let groups = if n_ts + n_swift == 0 { "crates" } else { "Rust crates / other languages" };
    println!("{groups} ({}):", rows.len());
    for (n, c) in rows.iter().take(20) {
        println!("  {n:>5}  {c}");
    }
    if rows.len() > 20 {
        println!("  … (+{} crates)", rows.len() - 20);
    }
}

// ─────────────────────────── bench (デモ / 計測) ───────────────────────────

/// best-of-N latency で count クエリを計測して 1 行出す。
pub(crate) fn timed<F: Fn() -> usize>(label: &str, f: F) -> usize {
    let mut best = Duration::MAX;
    let mut cnt = 0;
    for _ in 0..50 {
        let t = Instant::now();
        cnt = f();
        best = best.min(t.elapsed());
    }
    println!("  {:<52} = {:>7}  [{:?}]", label, cnt, best);
    cnt
}
