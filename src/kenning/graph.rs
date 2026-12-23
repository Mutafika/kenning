//! グラフ系クエリ (across / refs / impact / tests / path) と近い名前の提案。

use super::*;

/// `across <name>` — **全 repo 横断**: cache 内の全 repo db を走査し、name の定義・利用を鳥瞰する。
/// さらに SCIP symbol (グローバル一意) を extref と突き合わせ、**repo を跨いだ精密参照**
/// (例: 利用側 repo が enchudb::finish_with_oplog を使う行) を出す。RA は single-workspace なので出せない問い。
pub fn cmd_across(args: &[String]) {
    // db は使わない (cache 全走査) ので parse_opts の auto 魔法は通さない。
    let mut limit = 20usize;
    let mut name: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => { i += 1; if let Some(v) = args.get(i) { limit = v.parse().unwrap_or(20); } }
            other => name = Some(other.to_string()),
        }
        i += 1;
    }
    let Some(name) = name else {
        eprintln!("usage: kenning across <name> [--limit N]");
        return;
    };
    let Some(cache) = cache_dir() else { return };
    let mut dbs: Vec<String> = std::fs::read_dir(&cache)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path().to_string_lossy().to_string())
                .filter(|p| p.ends_with(".db"))
                .collect()
        })
        .unwrap_or_default();
    dbs.sort();
    if dbs.is_empty() {
        println!("# no index in the cache (~/.cache/kenning). Running kenning once in a repo creates one.");
        return;
    }

    // pass1: repo ごとの定義 / 確実 callers / 名前一致。定義の SCIP symbol を集める (pass2 の鍵)。
    let mut symbols: Vec<String> = Vec::new(); // 定義側のグローバル一意 symbol
    let mut opened = 0usize;
    println!("# across \"{name}\" — scanning {} repo indexes:", dbs.len());
    // db は互いに独立 (open は syscall 支配) なので thread で撒く。出力は入力順に戻すので決定的。
    let pass1: Vec<(String, Vec<String>, bool)> = par_dbs(&dbs, |dbp| {
        use std::fmt::Write as _;
        let mut out = String::new();
        let mut syms: Vec<String> = Vec::new();
        let Ok(db) = Database::open_readonly(dbp) else { return (out, syms, false) };
        let repo = read_meta(&db)
            .map(|(r, _)| r.rsplit('/').next().unwrap_or(&r).to_string())
            .unwrap_or_else(|| dbp.rsplit('/').next().unwrap_or(dbp).to_string());
        let (Some(file_t), Some(sym_t), Some(call_t)) = (db.get_table("file"), db.get_table("sym"), db.get_table("call")) else {
            return (out, syms, true);
        };
        // 修飾名 (`Engine::open_readonly`) でも通す: bare name で引いて container で絞る。
        let (bare, cont) = split_qualified(&name);
        let mut defs = sym_t.where_eq("name", bare).find().unwrap_or_default();
        if let Some(c) = cont {
            defs.retain(|&e| txt(sym_t.entity(e).get("container")) == c);
        }
        let name_calls = call_t.where_eq("callee", bare).find().unwrap_or_default().into_iter().filter(|&c| active_call(&call_t, c)).count();
        if defs.is_empty() && name_calls == 0 {
            return (out, syms, true);
        }
        let paths = file_paths(&file_t);
        let mut precise = 0usize;
        for &d in &defs {
            precise += call_t.where_eq("callee_sym", Value::Ref(d)).count().unwrap_or(0);
            let s = txt(sym_t.entity(d).get("symbol"));
            if !s.is_empty() {
                syms.push(s);
            }
        }
        let _ = writeln!(out, "{repo}: definitions {} / confirmed callers {} / name-matching calls {}", defs.len(), precise, name_calls);
        for &d in defs.iter().take(3) {
            let _ = writeln!(out, "  {}", fmt_sym(&sym_t, &paths, d));
        }
        (out, syms, true)
    });
    for (out, syms, ok) in pass1 {
        if ok {
            opened += 1;
        }
        print!("{out}");
        symbols.extend(syms);
    }

    // pass2: 定義 symbol を全 repo の extref と突き合わせ = repo を跨いだ精密参照。
    symbols.sort();
    symbols.dedup();
    if !symbols.is_empty() {
        let mut n_x = 0usize;
        let mut shown = 0usize;
        // pass1 と同じく db 単位で撒く。limit の適用は入力順に戻してから (出力は逐次版と同じ)。
        let pass2: Vec<Vec<String>> = par_dbs(&dbs, |dbp| {
            use std::fmt::Write as _;
            let mut lines: Vec<String> = Vec::new();
            let Ok(db) = Database::open_readonly(dbp) else { return lines };
            let Some(extref_t) = db.get_table("extref") else { return lines };
            let Some(file_t) = db.get_table("file") else { return lines };
            let repo = read_meta(&db)
                .map(|(r, _)| r.rsplit('/').next().unwrap_or(&r).to_string())
                .unwrap_or_default();
            let paths = file_paths(&file_t);
            for s in &symbols {
                for r in extref_t.where_eq("symbol", s.as_str()).find().unwrap_or_default() {
                    let er = extref_t.entity(r);
                    let p = paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default();
                    let mut line = String::new();
                    let _ = write!(line, "  ✕ {repo} → {name}: {p}:{}\t[{}]", num(er.get("line")), role_name(num(er.get("role"))));
                    lines.push(line);
                }
            }
            lines
        });
        for lines in pass2 {
            for line in lines {
                n_x += 1;
                if shown >= limit {
                    continue;
                }
                shown += 1;
                println!("{line}");
            }
        }
        if n_x > 0 {
            println!("# precise cross-repo refs (extref×SCIP symbol): {n_x}");
            if n_x > shown {
                println!("  … (+{} omitted)", n_x - shown);
            }
        } else {
            println!("# precise cross-repo refs: 0 (shown only when the using repo is baked)");
        }
    }
    eprintln!("# (scanned {opened}/{} dbs. Each repo is auto-updated when queried directly)", dbs.len());
}

/// cache 内の db を thread で撒いて処理し、**入力順**で結果を返す。
/// 1 db の open は syscall (open/fstat/mmap) 支配で CPU をほぼ使わないので、
/// 逐次だと db 数 × open 代がそのまま wall-clock に乗る。
pub(crate) fn par_dbs<T: Send>(dbs: &[String], f: impl Fn(&String) -> T + Sync) -> Vec<T> {
    let n = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(4).min(dbs.len());
    if n <= 1 {
        return dbs.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<T>>> = (0..dbs.len()).map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|sc| {
        for _ in 0..n {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(dbp) = dbs.get(i) else { break };
                let v = f(dbp);
                *slots[i].lock().unwrap() = Some(v);
            });
        }
    });
    slots.into_iter().map(|m| m.into_inner().unwrap().expect("slot filled")).collect()
}

/// SCIP role bit → 表示名。
pub(crate) fn role_name(r: u32) -> &'static str {
    if r & 1 != 0 { "def" }
    else if r & 4 != 0 { "write" }
    else if r & 2 != 0 { "import" }
    else if r & 8 != 0 { "read" }
    else { "ref" }
}

/// `refs <name> [container]` — 正確な find-all-refs (SCIP 全 occurrence の逆引き、要 --scip index)。
/// who-calls の上位互換: 呼び出しだけでなく読み/書き/型参照も含む全参照。
pub fn cmd_refs(args: &[String]) {
    let o = parse_opts(args);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning refs <name> [container] [--db P] [--limit N]");
        return;
    };
    let container = o.pos.get(1).map(String::as_str);
    let Some(db) = open_ro(&o.db) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let ref_t = db.get_table("ref").unwrap();
    let paths = file_paths(&file_t);

    if ref_t.all().count().unwrap() == 0 {
        println!("# the ref table is empty = indexed without SCIP → refs is always 0. `kenning bake` for precision; for now use `callers {name}` / `find {name}`.");
        return;
    }
    // SCIP は bake 時点のスナップショット。古いまま「0 refs」を返すと **静かな偽陰性** になるので、
    // 出力の最後で必ず言う (stderr の bake 推奨は見落とされる前提)。
    let stale = scip_stale_files(&db).filter(|u| *u >= SCIP_STALE_FILES);

    let defs = defs_of(&sym_t, name, container);
    if defs.is_empty() {
        println!("# \"{name}\" is not defined in the index.");
        suggest_similar(&sym_t, &paths, name);
        return;
    }

    // 同名多数 & container 未指定 → 定義ごとの参照数の要約 + 絞り方。
    if container.is_none() && defs.len() > 1 {
        let mut rows: Vec<(usize, EntityId)> = defs
            .iter()
            .map(|&d| (ref_t.where_eq("symbol_sym", Value::Ref(d)).count().unwrap(), d))
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.0));
        println!("# \"{name}\" is defined by {} types. Refs per definition:", defs.len());
        for (n, d) in rows.iter().take(o.limit) {
            let er = sym_t.entity(*d);
            let ct = txt(er.get("container"));
            println!("  {n:>5}  {}::{name}  ({})", if ct.is_empty() { FREE_FN.into() } else { ct }, txt(er.get("crate_")));
        }
        println!("# narrow: `refs {name} <container>`");
        return;
    }

    let mut total_refs = 0usize;
    for &d in &defs {
        println!("{}", fmt_sym(&sym_t, &paths, d));
        let refs = ref_t.where_eq("symbol_sym", Value::Ref(d)).find().unwrap();
        total_refs += refs.len();
        let mut rows: Vec<(String, u32, u32)> = refs
            .iter()
            .map(|&r| {
                let er = ref_t.entity(r);
                (paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default(), num(er.get("line")), num(er.get("role")))
            })
            .collect();
        rows.sort();
        println!("  {} refs:", rows.len());
        for (p, ln, role) in rows.iter().take(o.limit) {
            println!("    {p}:{ln}\t[{}]", role_name(*role));
        }
        if rows.len() > o.limit {
            println!("    {}", omitted(rows.len(), o.limit));
        }
    }
    // refs は SCIP 確定のみ = 精密だが cfg 非活性/未解析域は落ちる。superset が要るなら find/grep。
    println!("# confirmed SCIP refs only (never wrong). Inactive cfg / unanalyzed code is not included → superset: `find {name}` / grep.");
    match (stale, total_refs) {
        (Some(u), _) => println!("# ⚠ SCIP is stale ({u} files changed since the bake) → missing / 0 results may be false negatives. Re-run `kenning bake` or check `callers {name}` (the syn layer is always current)."),
        (None, 0) => println!("# 0 results = truly unreferenced, or not covered by SCIP (macro/cfg). Check `callers {name}`, which includes candidates."),
        _ => {}
    }
}

// ─────────────────────────── 多段 graph (推移的 callers / 呼び出し経路) ───────────────────────────
// call table = caller(sym) → callee_sym(sym) の有向 edge。確定 edge (callee_sym set) だけを辿る。
// grep も単発 LSP も出せない「推移的な影響範囲 / 経路」を edge 逆引き µs で出す。

/// 名前が index に無い時の発見導線: 近い定義名を数件提案する。
/// `foo_bar` を `_` 分割し、長さ 4+ の token を含む定義名を拾う (typo/部分名を救う)。
/// 例: `finish_oplog` → token [finish, oplog] → `finish_with_oplog` が引っかかる。
/// 近い名前の提案に使う token / 定義名の最小長。これ未満 (`_` / `Op` / `id`) は
/// 何にでも含まれるので「近い」の根拠にならない。
pub(crate) const SUGGEST_MIN_TOKEN: usize = 4;

/// `name` を提案用 token に分解 (小文字化済み、`_`/記号区切り、短い断片は捨てる)。
pub(crate) fn suggest_tokens(lname: &str) -> Vec<&str> {
    lname.split(|c: char| c == '_' || !c.is_alphanumeric()).filter(|t| t.len() >= SUGGEST_MIN_TOKEN).collect()
}

/// 名前を語に割る (`_` / 記号 / camelCase の境目、小文字化)。`cache_ls_and_prune` → cache / ls / and / prune。
pub(crate) fn name_words(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

/// `hay` の語の並びの中に、`needle` が**語の頭から**現れるか (`_` 区切りで比べる)。
/// 語の途中の一致 (`run` → p**run**e) は数えない (#17: 長い test 名が候補の上位を占めていた)。
fn at_word_start(hay: &[String], needle: &str) -> bool {
    !needle.is_empty() && format!("_{}", hay.join("_")).contains(&format!("_{needle}"))
}

/// 定義名 `dn` が問い合わせ `lname` (小文字) にどれだけ近いか。語の頭で一致する token 数 + 全体が語の頭から
/// 現れれば 1 点。逆包含 (`lname` が `dn` を含む) は `dn` が十分長い時だけ — 短い定義名は何にでも含まれる
/// (`copy_sparse` の候補に `_` や `Op` が出ていた)。
pub(crate) fn suggest_score(tokens: &[&str], lname: &str, dn: &str) -> u32 {
    let words = name_words(dn);
    let mut score = tokens.iter().filter(|t| words.iter().any(|w| w.starts_with(**t))).count() as u32;
    let qwords = name_words(lname);
    let whole = qwords.join("_");
    if at_word_start(&words, &whole) || (words.join("").len() >= SUGGEST_MIN_TOKEN && at_word_start(&qwords, &words.join("_"))) {
        score += 1;
    }
    score
}

/// 比較用の正規化キー: 小文字 + 区切り (`_` / 記号) 除去。`CmdRead` / `cmdRead` / `cmd_read` が
/// 同じキーになる。token 分割だけでは snake↔camel の取り違えを 1 件も救えなかったので足した層。
pub(crate) fn norm_key(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// 編集距離 (Levenshtein) が `max` 以下か。長さ差で早期棄却 + 行の最小値が `max` を超えたら打ち切り
/// なので、全 symbol に回しても実質定数時間 (`cmd_reed` → `cmd_read` のような 1 文字違いを救う)。
pub(crate) fn edit_within(a: &str, b: &str, max: usize) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(cur[j]);
        }
        if row_min > max {
            return false; // この行から先は縮まない
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()] <= max
}

/// 正規化キー同士の近さ (token 層に上乗せする点)。完全一致 (書き方違いだけ) を最優先、
/// 次に typo、最後に包含。**綴りがほぼ一致する名前は、部分一致の山より必ず上に出す** —
/// 同点だと `run_index_iner` の 1 位が (名前順で) `index` になり、正解が埋もれた。
/// typo 許容は短い名前ほど狭い (`cmd_refs` のような別 symbol を候補に混ぜないため)。
pub(crate) fn suggest_score_norm(q: &str, d: &str) -> u32 {
    let (qkey, dkey) = (norm_key(q), norm_key(d));
    let (qkey, dkey) = (qkey.as_str(), dkey.as_str());
    if qkey.is_empty() || dkey.is_empty() {
        return 0;
    }
    if qkey == dkey {
        return 6; // CmdRead / cmdread → cmd_read (区切りと大小だけの違い)
    }
    let max = if qkey.len() <= 8 { 1 } else { 2 };
    if edit_within(qkey, dkey, max) {
        return 5; // cmd_reed → cmd_read
    }
    // 部分名 (readtextfile ⊃ readtext)。包含は長い側の語の頭から始まる時だけ (prune ⊅ run、#17)。
    let (long, short) = if qkey.len() >= dkey.len() { (q, dkey) } else { (d, qkey) };
    let starts: Vec<usize> = name_words(long).iter().scan(0, |at, w| { let s = *at; *at += w.len(); Some(s) }).collect();
    let lkey = norm_key(long);
    if short.len() >= SUGGEST_MIN_TOKEN && lkey.match_indices(short).any(|(i, _)| starts.contains(&i)) {
        return 2;
    }
    0
}

pub(crate) fn suggest_similar(sym_t: &Table, paths: &Paths, name: &str) {
    let lname = name.to_lowercase();
    let tokens = suggest_tokens(&lname);
    let mut best: HashMap<String, (u32, EntityId)> = HashMap::new(); // name → (score, 代表 eid)
    for e in sym_t.all().find().unwrap() {
        let dn = txt(sym_t.entity(e).get("name"));
        // token 層 (部分名) + 正規化層 (書き方違い / typo) の合算。片方が 0 でも他方で救う。
        let score = suggest_score(&tokens, &lname, &dn) + suggest_score_norm(name, &dn);
        if score > 0 {
            let slot = best.entry(dn).or_insert((0, e));
            if score > slot.0 { *slot = (score, e); }
        }
    }
    if best.is_empty() {
        println!("# no similar names. Search with `find <substring>`.");
        return;
    }
    let mut ranked: Vec<(u32, String, EntityId)> = best.into_iter().map(|(n, (s, e))| (s, n, e)).collect();
    // score 降順 → 非 test を先 (名前を引く時はたいてい本体を探している) → 短い名前を先 → 名前昇順 (#17)
    let is_test = |e: EntityId| num(sym_t.entity(e).get("is_test")) == 1;
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(is_test(a.2).cmp(&is_test(b.2))).then(a.1.len().cmp(&b.1.len())).then(a.1.cmp(&b.1)));
    println!("# no \"{name}\". Similar names:");
    for (_, n, e) in ranked.iter().take(8) {
        let er = sym_t.entity(*e);
        let ct = txt(er.get("container"));
        let qn = if ct.is_empty() { n.clone() } else { format!("{ct}::{n}") };
        let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
        println!("  {qn}\t{path}:{}", num(er.get("line")));
    }
}

/// `Type::method` / `mod::name` を (name, container) に割る。Rust の symbol 名に `::` は無いので誤爆しない。
/// **kenning 自身の出力が修飾名を出す** (提案の `Engine::open_readonly`、callers の `IndexLock::acquire`) のに
/// それを次のコマンドに渡すと「無い。近い名前: Engine::open_readonly」と自己矛盾していたので、入口で受ける。
/// `a::b::c` は直近の親を container にする (`b`)。
pub(crate) fn split_qualified(s: &str) -> (&str, Option<&str>) {
    match s.rsplit_once("::") {
        Some((c, n)) if !c.is_empty() && !n.is_empty() => (n, Some(c.rsplit("::").next().unwrap_or(c))),
        _ => (s, None),
    }
}

/// self を取らない fn / method (自由関数 / `Type::new` 形の関連関数)。`x.f()` / `self.f()` の形では呼べない (#16)。
/// recv 列が無い (旧 index / fn 以外) なら false = 分からないので候補から外さない。
pub(crate) fn takes_no_self(sym_t: &Table, d: EntityId) -> bool {
    let r = sym_t.entity(d).get("recv");
    r.is_some() && num(r) == 0
}
/// 呼び出しが method 構文 (`x.f()` / `self.f()`) か。
pub(crate) fn is_method_syntax(call_t: &Table, c: EntityId) -> bool {
    num(call_t.entity(c).get("is_method")) >= M_RECV
}

/// 自由関数 (container 無し) の表記。出力 (`callers` の同名一覧の `·::f`) と入力で同じ印を使う。
/// 入力は打ちやすい `-` も受ける。同じ file に `Type::f` と自由関数 `f` が並ぶと path: では割れないので要る。
pub(crate) const FREE_FN: &str = "·";
/// 入力の container 指定を sym の container 値に直す (自由関数の印 → "")。
pub(crate) fn container_arg(c: &str) -> &str {
    if c == FREE_FN || c == "-" { "" } else { c }
}

/// name[+container] → 定義 eid 群 (def/read/callers/callees/refs/impact/tests/path 共通、DRY)。
/// container 未指定なら `Type::method` 形を分解して受ける (出力 → 次のコマンドの往復を閉じる)。
pub(crate) fn defs_of(sym_t: &Table, name: &str, container: Option<&str>) -> Vec<EntityId> {
    // 名前は常に分解する (`read C::dup C` のように両方来ても壊れない)。container は明示が優先。
    let (name, parsed) = split_qualified(name);
    let container = container.or(parsed);
    let mut defs = sym_t.where_eq("name", name).find().unwrap();
    if let Some(c) = container.map(container_arg) {
        defs.retain(|&e| txt(sym_t.entity(e).get("container")) == c);
    }
    defs
}

/// 推移的に到達不能な定義 (= 消せる候補) を **保守的な規則の反復**で求める。
///
/// 前向き到達性 (root から辿って着かない物 = dead) は理屈は正しいが、**call graph の解決率に
/// 直結する**: 未解決 edge があるとそこで伝播が止まり、生きている物まで dead に見える
/// (enchudb は bake 済み・解決率 41.7% でも 354 件の過大報告になった)。
///
/// そこで逆向きの保守規則を反復する: 「live な定義からの流入が 1 本も無い非 root」を落とし、
/// 落ちた物からの流入を無効化して、また落とす — 収束するまで。流入は **確定 edge だけでなく
/// 名前一致 (未解決の候補) も数える**ので、解決できなかった呼び出しは「生きている証拠」として
/// 効く。1 段しか見ない `callers:0` と違い、鎖や相互再帰の dead な塊もまとめて出る
/// (enchudb で「消す → 再実行 → また 1 件」を 3 周した実例への対処)。
/// root = pub / #[test] / trait 実装 / `main` / no_mangle 等の外向き属性 / item 直下マクロからの参照。
pub(crate) fn dead_by_elimination(call_t: &Table, sym_t: &Table) -> HashSet<EntityId> {
    // 名前 → その名前を持つ全定義 (未解決の呼び出しは「その名前の定義すべてへの流入」として数える)。
    let mut by_name: HashMap<(u32, String), Vec<EntityId>> = HashMap::new();
    let all_syms = sym_t.all().find().unwrap_or_default();
    let (other_syms, other_calls) = (non_rust_rows(sym_t), non_rust_rows(call_t));
    let sym_lang = |e: EntityId| other_syms.get(&e).copied().unwrap_or(LANG_RUST);
    for &e in &all_syms {
        by_name.entry((sym_lang(e), txt(sym_t.entity(e).get("name")))).or_default().push(e);
    }
    let no_self: HashSet<EntityId> = all_syms.iter().copied().filter(|&e| takes_no_self(sym_t, e)).collect();
    // call 表を 1 パスして「誰から誰へ」を作る (node ごとに query すると repo 規模で効く)。
    // caller 無し (item 直下のマクロ) は永久 root 扱い = そこからの流入は常に live。
    let mut inbound: HashMap<EntityId, Vec<Option<EntityId>>> = HashMap::new(); // 流入先 → 流入元 (None = item 直下)
    let rows = call_t.all().find();
    for c in rows.unwrap_or_default() {
        let er = call_t.entity(c);
        let from = match er.get("caller") {
            Some(Value::Ref(f)) => Some(f),
            _ => None,
        };
        // 値参照の行き先と保留は TS / Swift だけ。
        let target = er.get("callee_sym");
        let lang = other_calls.get(&c).copied().unwrap_or(LANG_RUST);
        if lang != LANG_RUST && !active_call(call_t, c) { continue; }
        match target.or_else(|| if lang == LANG_RUST { None } else { er.get("value_sym") }) {
            Some(Value::Ref(t)) => inbound.entry(t).or_default().push(from),
            _ => {
                let method = is_method_syntax(call_t, c);
                for &t in by_name.get(&(lang, txt(er.get("callee")))).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if !(method && no_self.contains(&t)) {
                        inbound.entry(t).or_default().push(from);
                    }
                }
            }
        }
    }
    // cfg で分岐した同名定義 (`#[cfg(unix)] fn f` と `#[cfg(not(unix))] fn f`) は、**syn は両方**
    // 読むが SCIP は活性側しか知らないため、非活性側に流入が付かず必ず dead に見える。
    // 索引が cfg-blind であることの副作用なので、cfg 属性を持つ同名多重定義は候補から外す。
    let cfg_twin: HashSet<EntityId> = all_syms
        .iter()
        .copied()
        .filter(|&e| {
            let er = sym_t.entity(e);
            txt(er.get("attrs")).contains("cfg(")
                && by_name.get(&(sym_lang(e), txt(er.get("name")))).is_some_and(|v| v.len() > 1)
        })
        .collect();
    // root かどうかは周回で変わらないので先に 1 度だけ決める。
    let suspects: Vec<EntityId> = all_syms.iter().copied().filter(|e| !cfg_twin.contains(e) && !is_live_root(sym_t, *e)).collect();
    let mut dead: HashSet<EntityId> = HashSet::new();
    loop {
        let mut newly = Vec::new();
        for &e in &suspects {
            if dead.contains(&e) {
                continue;
            }
            let alive_in = inbound
                .get(&e)
                .map(|v| v.iter().any(|f| match f {
                    None => true,                              // item 直下からの参照 = 常に live
                    Some(f) => *f != e && !dead.contains(f),   // 自己再帰は生存の根拠にしない
                }))
                .unwrap_or(false);
            if !alive_in {
                newly.push(e);
            }
        }
        if newly.is_empty() {
            break;
        }
        dead.extend(newly);
    }
    dead
}

/// 到達性の起点になる定義か。外から呼ばれ得る = call 表に現れなくても生きている物。
pub(crate) fn is_live_root(sym_t: &Table, e: EntityId) -> bool {
    let er = sym_t.entity(e);
    let kind = num(er.get("kind"));
    if (kind != K_FN && kind != K_METHOD) || num(er.get("lang")) != LANG_RUST {
        return true; // 型 / 定数は「呼ばれる」物ではない。call graph からは死活を判定できないので触らない
    }
    if num(er.get("vis")) == V_PUB || num(er.get("is_test")) == 1 || num(er.get("trait_impl")) == 1 {
        return true; // 外部 crate / テストランナー / trait dispatch から入ってくる
    }
    if txt(er.get("name")) == "main" {
        return true; // エントリポイント
    }
    let a = txt(er.get("attrs")).to_lowercase();
    ["no_mangle", "export_name", "proc_macro", "wasm_bindgen", "ctor", "used"].iter().any(|k| a.contains(k))
}

/// s を **確定させずに参照している** caller。値渡し (`map(s)`) と受け手不明の method 呼び
/// (`x.s()`) は callee_sym を持たない (誤確定を避けて候補どまりにしている) ので名前で引く。
/// 名前が一意な定義を指す時だけ辿る — 同名が複数あると誰への参照か決まらないため。
/// これが無いと「変えると壊れる範囲」に穴が空く (`sig_text` の impact が 0 sym と出ていた。実際は 45)。
pub(crate) fn value_ref_callers(call_t: &Table, sym_t: &Table, s: EntityId) -> Vec<EntityId> {
    if num(sym_t.entity(s).get("lang")) != LANG_RUST { return Vec::new(); }
    let name = txt(sym_t.entity(s).get("name"));
    let same = sym_t.where_eq("name", name.as_str()).find().unwrap_or_default();
    let unique = same.len() == 1 || same.into_iter().filter(|&e| num(sym_t.entity(e).get("lang")) == LANG_RUST).count() == 1;
    if name.is_empty() || !unique {
        return Vec::new();
    }
    call_t
        .where_eq("callee", name.as_str())
        .find()
        .unwrap_or_default()
        .into_iter()
        .filter(|&c| matches!(num(call_t.entity(c).get("res")), R_VALUE | R_METHOD) && num(call_t.entity(c).get("lang")) == LANG_RUST)
        .filter_map(|c| caller_of(call_t, c))
        .collect()
}

/// これだけの sym に届いたら、辿る列の索引を先に組む。enchudb 0.38.2 以降の等値の引きは、索引を組まずに列をなめて答え、
/// 列 12 回分なめてから組む (enchudb#1076)。1 問で終わる `callers` には速いが、辿る問いは 1 sym につき同じ列を
/// 2 回ほど引くので、なめた分がまるごと上乗せになる (v0.8.2 比で `impact` が 1.1〜1.4 倍遅い)。
pub(crate) const WARM_REACHED: usize = 3;

/// `cols` の索引を今組む (列ごとに並列)。組んであれば何もしないのと同じ。
pub(crate) fn warm_columns(db: &Database, cols: &[(&Table, &str)]) {
    let build = |hid| db.engine().count_range_by_id(hid, 0, 0); // 範囲の問いは必ず索引を組む
    let mut ids = cols.iter().filter_map(|(t, c)| t.himo_id(c));
    let here = ids.next();
    std::thread::scope(|sc| {
        for hid in ids {
            sc.spawn(move || build(hid));
        }
        here.map(build);
    });
}

/// `from` の caller を辿る時に sym ごとに引く列。`value_sym` を引くのは TS だけ (言語をまたぐ辺は無い)。
fn warm_caller_columns(db: &Database, call_t: &Table, sym_t: &Table, from: EntityId) {
    let cols = [(call_t, "callee_sym"), (call_t, "callee"), (sym_t, "name"), (call_t, "value_sym")];
    let ts = num(sym_t.entity(from).get("lang")) == LANG_TS;
    warm_columns(db, if ts { &cols } else { &cols[..3] });
}

/// 逆方向 BFS: 起点 = 全定義。depth 別に caller を層状に集める (impact / tests 共用)。
/// `follow_value` で値渡し参照の edge も辿る (既定 on — 影響範囲の問いは**見落としの方が危険**)。
/// 返り値 ([depth1 の層, depth2 の層, …], 値参照 edge で初めて到達した sym 数)。起点は含まない。
pub(crate) fn caller_bfs(db: &Database, call_t: &Table, sym_t: &Table, defs: &[EntityId], follow_value: bool) -> (Vec<Vec<EntityId>>, usize) {
    let mut depth: HashMap<EntityId, u32> = defs.iter().map(|&d| (d, 0)).collect();
    let mut frontier: Vec<EntityId> = defs.to_vec();
    let mut by_depth: Vec<Vec<EntityId>> = Vec::new();
    let mut n_via_value = 0usize;
    let mut d = 0u32;
    let mut warm = false;
    while !frontier.is_empty() && d < 64 {
        if !warm && depth.len() >= WARM_REACHED {
            warm_caller_columns(db, call_t, sym_t, frontier[0]);
            warm = true;
        }
        let mut next = Vec::new();
        for &s in &frontier {
            let confirmed = direct_callers(call_t, s);
            let n_conf = confirmed.len();
            let via: Vec<EntityId> = if follow_value { value_ref_callers(call_t, sym_t, s) } else { Vec::new() };
            for (i, caller) in confirmed.into_iter().chain(via).enumerate() {
                if let std::collections::hash_map::Entry::Vacant(e) = depth.entry(caller) {
                    e.insert(d + 1);
                    next.push(caller);
                    if i >= n_conf {
                        n_via_value += 1; // 確定 edge でなく値参照で初めて届いた
                    }
                }
            }
        }
        if !next.is_empty() {
            by_depth.push(next.clone());
        }
        frontier = next;
        d += 1;
    }
    (by_depth, n_via_value)
}

/// s を確定 edge で呼ぶ直接 caller の sym eid 群 (逆方向)。
pub(crate) fn direct_callers(call_t: &Table, s: EntityId) -> Vec<EntityId> {
    call_t
        .where_eq("callee_sym", Value::Ref(s))
        .find()
        .unwrap()
        .into_iter()
        .filter_map(|c| caller_of(call_t, c))
        .collect()
}

/// Rust 以外の行 → 言語。全行を舐める集計で 1 行ずつ lang を読むと Rust だけの repo が 2〜3 割遅くなるので、
/// 少ない側を索引から先に引いておく (Rust だけなら空)。
fn non_rust_rows(t: &Table) -> HashMap<EntityId, u32> {
    [LANG_TS, LANG_SWIFT].iter().flat_map(|&l| t.where_eq("lang", l).find().unwrap().into_iter().map(move |e| (e, l))).collect()
}

/// `s` を行き先とする記録すべて (呼び出し + 値参照)。呼び名が定義名と違う TS の import も含む。
pub(crate) fn calls_targeting(call_t: &Table, s: EntityId) -> Vec<EntityId> {
    ["callee_sym", "value_sym"].iter().flat_map(|col| call_t.where_eq(col, Value::Ref(s)).find().unwrap()).collect()
}

/// 候補経由で辿る時、候補 edge を何本まで重ねるか。1 本ごとに「名前一致だけ」の推測が 1 回入るので、
/// 重ねるほど見当違いが混ざる。tokio `tests Sleep::reset` で実行時の正解 35 本は全部 1 本以内
/// (1 本 = 候補 39 件、2 本 = 491 件でほぼ全部ノイズ)。
pub(crate) const CAND_HOPS_MAX: u32 = 1;
/// 1 つの sym の候補 caller がこれを超えたら辿らない (名前を出して `callers` に回す)。同名定義が多い
/// 名前 (`spawn` 111 / `block_on` 217) は、未確定の呼び出しが全部の同名定義の候補になって結果を埋める。
/// trait 経由で要る物は小さい (tokio の `Stream::poll_next` 実装 31)。
pub(crate) const CAND_FANOUT_MAX: usize = 64;

/// s を **呼んでいるかもしれない** caller (確定しなかった edge)。`callers` の ⚠候補と同じ集合 =
/// 名前一致で callee_sym が無い呼び出し。加えて trait 実装の method は trait 経由で呼ばれるので:
/// - 外部 trait の実装 (`impl Stream for X` の `poll_next`) → `[external]` に落ちた同名の呼び出しも候補
/// - repo の trait の実装 → trait の宣言 (`T::f`) に確定した呼び出しも候補 (動的 dispatch の行き先)
pub(crate) fn cand_callers(call_t: &Table, sym_t: &Table, s: EntityId) -> Vec<EntityId> {
    let er = sym_t.entity(s);
    let name = txt(er.get("name"));
    if name.is_empty() {
        return Vec::new();
    }
    let tr = txt(er.get("impl_trait"));
    if tr == "Drop" {
        return Vec::new(); // `x.drop()` は書けない (E0040)。`drop(x)` は std::mem::drop
    }
    let no_self = takes_no_self(sym_t, s);
    // lang は索引で絞らない: 言語 1 つの行は表のほぼ全部で、積を取る方が callee の数行を見るより桁違いに重い。
    let lang = num(er.get("lang"));
    let mut out: Vec<EntityId> = call_t
        .where_eq("callee", name.as_str())
        .find()
        .unwrap_or_default()
        .into_iter()
        .filter(|&c| {
            let ce = call_t.entity(c);
            if matches!(ce.get("callee_sym"), Some(Value::Ref(_))) {
                return false;
            }
            if lang != LANG_RUST {
                if num(ce.get("res")) == R_PENDING_VALUE {
                    return false;
                }
                if let Some(Value::Ref(target)) = ce.get("value_sym") {
                    return target == s; // 同名の別定義には伝播させない
                }
            }
            if num(ce.get("res")) == R_EXTERNAL && tr.is_empty() {
                return false; // 外部に落ちた呼び出しが候補になるのは trait 実装だけ
            }
            (!no_self || !is_method_syntax(call_t, c)) && num(ce.get("lang")) == lang
        })
        .filter_map(|c| caller_of(call_t, c))
        .collect();
    if num(er.get("lang")) == LANG_TS {
        out.extend(call_t.where_eq("value_sym", Value::Ref(s)).find().unwrap().into_iter().filter_map(|c| caller_of(call_t, c)));
        out.sort_unstable();
        out.dedup();
    }
    if !tr.is_empty() {
        for d in sym_t.where_eq("name", name.as_str()).find().unwrap_or_default() {
            let de = sym_t.entity(d);
            if d != s && num(de.get("lang")) == LANG_RUST && txt(de.get("container")) == tr && txt(de.get("impl_trait")).is_empty() {
                out.extend(direct_callers(call_t, d));
            }
        }
    }
    out.retain(|&c| c != 0); // caller 未 set (item 直下のマクロ引数など) は辿れない
    out
}

/// 確定 edge だけでは届かず、候補 edge を 1〜`CAND_HOPS_MAX` 本通って初めて届く caller。
/// 0-1 BFS (確定 / 値参照 edge = 0、候補 edge = 1。値参照も辿る = `--confirmed-only` でない時だけ呼ぶ) で候補の本数を最小にした到達。`reached` = 確定側で
/// 届いた sym (起点含む)。返り値 = ((sym, 通った候補 edge の本数) — 本数が少ないほど確からしい,
/// 候補が多すぎて辿らなかった (sym, 候補数))。
pub(crate) fn cand_reach(db: &Database, call_t: &Table, sym_t: &Table, reached: &HashSet<EntityId>) -> CandReach {
    let mut wide: Vec<(EntityId, usize)> = Vec::new();
    let mut hops: HashMap<EntityId, u32> = reached.iter().map(|&e| (e, 0)).collect();
    let mut dq: std::collections::VecDeque<EntityId> = reached.iter().copied().collect();
    let mut warm = false;
    while let Some(s) = dq.pop_front() {
        if !warm && hops.len() >= WARM_REACHED {
            warm_caller_columns(db, call_t, sym_t, s);
            warm = true;
        }
        let h = hops[&s];
        let mut free = direct_callers(call_t, s);
        free.extend(value_ref_callers(call_t, sym_t, s));
        for c in free {
            if hops.get(&c).is_none_or(|&x| x > h) {
                hops.insert(c, h);
                dq.push_front(c);
            }
        }
        if h >= CAND_HOPS_MAX {
            continue;
        }
        let cc = cand_callers(call_t, sym_t, s);
        if cc.len() > CAND_FANOUT_MAX {
            wide.push((s, cc.len()));
            continue;
        }
        for c in cc {
            if hops.get(&c).is_none_or(|&x| x > h + 1) {
                hops.insert(c, h + 1);
                dq.push_back(c);
            }
        }
    }
    wide.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    (hops.into_iter().filter(|(e, h)| *h > 0 && !reached.contains(e)).collect(), wide)
}

/// `cand_reach` の返り値: (候補経由で届いた (sym, 本数), 候補が多すぎて辿らなかった (sym, 候補数))。
pub(crate) type CandReach = (Vec<(EntityId, u32)>, Vec<(EntityId, usize)>);

/// 辿らなかった sym を名前で出す (黙って切ると「候補も全部見た」と誤読される)。
pub(crate) fn print_wide(sym_t: &Table, wide: &[(EntityId, usize)]) {
    if wide.is_empty() {
        return;
    }
    let list: Vec<String> = wide.iter().take(5).map(|&(e, n)| format!("{} ({n})", sym_qual(sym_t, e))).collect();
    let more = if wide.len() > 5 { format!(" and {} more", wide.len() - 5) } else { String::new() };
    println!("# not followed (more than {CAND_FANOUT_MAX} candidate callers): {}{more} — names with many same-named definitions. If needed, see the ⚠ of `callers <qualified name>`", list.join(", "));
}

/// `defs` から確定 edge で (推移的に) 届く sym (起点は含まない)。`search reachable-from:X` の集合。
pub(crate) fn callee_closure(db: &Database, call_t: &Table, defs: &[EntityId]) -> HashSet<EntityId> {
    let mut seen: HashSet<EntityId> = HashSet::new();
    let mut stack: Vec<EntityId> = defs.to_vec();
    let mut warm = false;
    while let Some(s) = stack.pop() {
        if !warm && seen.len() >= WARM_REACHED {
            warm_columns(db, &[(call_t, "caller")]);
            warm = true;
        }
        for c in direct_callees(call_t, s) {
            if seen.insert(c) {
                stack.push(c);
            }
        }
    }
    for d in defs {
        if !direct_callees(call_t, *d).contains(d) {
            seen.remove(d); // 再帰していない起点は自分を含めない
        }
    }
    seen
}

/// s が確定 edge で呼ぶ直接 callee の sym eid 群 (前方)。
pub(crate) fn direct_callees(call_t: &Table, s: EntityId) -> Vec<EntityId> {
    call_t
        .where_eq("caller", Value::Ref(s))
        .find()
        .unwrap()
        .into_iter()
        .filter_map(|c| match call_t.entity(c).get("callee_sym") {
            Some(Value::Ref(e)) => Some(e),
            _ => None,
        })
        .collect()
}

/// sym eid 群を (path, line) 昇順で `path:line<TAB>詳細` 出力 (limit 超は件数明示)。
pub(crate) fn print_sym_layer(sym_t: &Table, paths: &Paths, eids: &[EntityId], limit: usize, indent: &str) {
    let mut rows: Vec<(String, u32, EntityId)> = eids
        .iter()
        .map(|&e| (paths.get(&ref_of(sym_t.entity(e).get("file"))).cloned().unwrap_or_default(), num(sym_t.entity(e).get("line")), e))
        .collect();
    rows.sort();
    for (_, _, e) in rows.iter().take(limit) {
        println!("{indent}{}", fmt_sym(sym_t, paths, *e));
    }
    if rows.len() > limit {
        println!("{indent}{}", omitted(rows.len(), limit));
    }
}

/// `impact <name> [container] [--confirmed-only]` — 推移的 callers (逆方向 BFS)。
/// 「これを変えると壊れる範囲」= **見落としの方が危険**な問いなので、既定では値渡し参照
/// (`map(f)`、名前が一意な時だけ) も辿る。確定 edge だけ見たい時は `--confirmed-only`。
pub fn cmd_impact(args: &[String]) {
    let follow_value = !args.iter().any(|a| a == "--confirmed-only");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--confirmed-only").cloned().collect();
    let o = parse_opts(&rest);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning impact <name> [container] [crate:X] [path:S] [--confirmed-only] [--db P] [--limit N]");
        return;
    };
    run_impact(&o.db, name, &Narrow::parse(&o.pos[1..]), o.limit, follow_value);
}

pub(crate) fn run_impact(db_path: &str, name: &str, narrow: &Narrow, limit: usize, follow_value: bool) {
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
    let (by_depth, via_value) = caller_bfs(&db, &call_t, &sym_t, &defs, follow_value);
    for &def in &defs {
        println!("{}", fmt_sym(&sym_t, &paths, def));
    }
    let total: usize = by_depth.iter().map(|v| v.len()).sum();
    for (i, layer) in by_depth.iter().enumerate() {
        println!("  depth {} ({} sym){}:", i + 1, layer.len(), if i == 0 { " = direct callers" } else { "" });
        print_sym_layer(&sym_t, &paths, layer, limit, "    ");
    }
    let (cand, wide) = if follow_value { cand_only(&db, &call_t, &sym_t, &defs, &by_depth) } else { Default::default() };
    let cand: Vec<EntityId> = cand.into_iter().map(|(e, _)| e).collect();
    if !cand.is_empty() {
        println!("  via candidates ({} sym = reached through up to {CAND_HOPS_MAX} candidate edges, including callbacks. Needs a look):", cand.len());
        print_sym_layer(&sym_t, &paths, &cand, limit, "    ");
    }
    let via = match (follow_value, via_value) {
        (false, _) => " (confirmed edges only = lower bound of the impact. Candidate/unresolved edges not counted → check with `callers`)".to_string(),
        (true, 0) => " (confirmed edges only)".to_string(),
        (true, n) => format!(" ({n} sym of these via pass-by-value refs `map(f)` = not confirmed edges. Confirmed only: `--confirmed-only`)"),
    };
    if follow_value {
        println!("# transitive callers: {total} sym{via} + {} sym via candidates — together they follow name-matching calls up to {CAND_HOPS_MAX} hops (no need to add grep results)", cand.len());
        print_wide(&sym_t, &wide);
    } else {
        println!("# transitive callers: {total} sym{via}");
    }
}

/// 確定側の BFS (`layers`) で届かず、候補 edge を通って初めて届く sym と、その本数。impact / tests 共用。
pub(crate) fn cand_only(db: &Database, call_t: &Table, sym_t: &Table, defs: &[EntityId], layers: &[Vec<EntityId>]) -> CandReach {
    let mut reached: HashSet<EntityId> = defs.iter().copied().collect();
    reached.extend(layers.iter().flatten().copied());
    cand_reach(db, call_t, sym_t, &reached)
}

/// `tests <name> [container]` — この sym を (推移的に) 呼ぶテスト = impact ∩ is_test。
/// 「これを変えたらどのテストを回すか」を 1 コマンドで。
pub fn cmd_tests(args: &[String]) {
    let follow_value = !args.iter().any(|a| a == "--confirmed-only");
    let mut rest: Vec<String> = args.iter().filter(|a| *a != "--confirmed-only").cloned().collect();
    let since = take_option(&mut rest, "--since");
    let o = parse_opts(&rest);
    if since.is_some() != o.pos.is_empty() {
        eprintln!("usage: kenning tests (<name> [container] [crate:X] [path:S] | --since <git ref>) [--confirmed-only] [--db P] [--limit N]");
        std::process::exit(2);
    }
    let Some(db) = open_ro(&o.db) else { std::process::exit(2) };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);
    let limit = o.limit;
    let (defs, name) = if let Some(gitref) = &since {
        let defs = changed_tests::changed_functions(&db, gitref).unwrap_or_else(|err| {
            eprintln!("# {err}");
            std::process::exit(2);
        });
        if defs.is_empty() { return; }
        (defs, "changed functions/methods")
    } else {
        let name = &o.pos[0];
        let narrow = Narrow::parse(&o.pos[1..]);
        let defs = narrow.defs(&sym_t, &paths, name);
        if defs.is_empty() {
            println!("# \"{name}\" is not defined in the index{}.", narrow.describe());
            suggest_similar(&sym_t, &paths, name);
            return;
        }
        for &def in &defs {
            println!("{}", fmt_sym(&sym_t, &paths, def));
        }
        (defs, name.as_str())
    };
    let selected = select_tests(&db, &call_t, &sym_t, &paths, &defs, follow_value, since.is_some());
    selected.print_rows(&sym_t, &paths, limit);
    let TestSelection { rows, direct_count, via_value, wide } = selected;
    if rows.is_empty() {
        let how = if follow_value { "confirmed edges + pass-by-value refs + candidate edges" } else { "confirmed edges only. Drop `--confirmed-only` for candidate edges" };
        println!("# no tests reach {name} ({how})");
        print_outside_tests(&call_t, &sym_t, &defs);
        print_wide(&sym_t, &wide);
        return;
    }
    let how = match (follow_value, via_value) {
        (false, _) => "confirmed edges only = lower bound".to_string(),
        (true, 0) => "confirmed edges only".to_string(),
        (true, n) => format!("paths include {n} sym via pass-by-value refs. Confirmed only: `--confirmed-only`"),
    };
    println!("# tests that reach {name}: [dN] {} confirmed ({how})", direct_count);
    if rows.len() > limit {
        println!("# ⚠ the list above is cut at {limit} — for a complete answer, `--limit 0` shows all {}", rows.len());
    }
    if follow_value {
        println!(
            "# [cN] {} via candidates = reached through N candidate edges (possible callback, trait dispatch or unknown receiver). Check both [d] and [c] when choosing tests.",
            rows.len() - direct_count
        );
        print_wide(&sym_t, &wide);
    }
    print_outside_tests(&call_t, &sym_t, &defs);
    // そのまま貼れる実行ヒント (libtest は複数 filter を OR で受ける)。
    let names: Vec<String> = rows.iter().map(|(_, e)| txt(sym_t.entity(*e).get("name"))).collect::<HashSet<_>>().into_iter().collect();
    if rows.iter().any(|(_, e)| num(sym_t.entity(*e).get("lang")) != LANG_RUST) { return; }
    if names.len() <= TESTS_HINT_MAX {
        let mut ns = names;
        ns.sort();
        println!("# run: cargo test -- {}", ns.join(" "));
    } else if since.is_some() {
        println!("# run: cargo test");
    }
}

/// `cargo test -- <filter...>` のヒントに載せる最大テスト数。
pub(crate) const TESTS_HINT_MAX: usize = 8;

/// `beforeEach` や `describe` 直下の呼び出しは、どのテストの物とも言えない。黙って落とさず件数で言う。
fn print_outside_tests(call_t: &Table, sym_t: &Table, defs: &[EntityId]) {
    let ts = defs.iter().filter(|&&d| num(sym_t.entity(d).get("lang")) == LANG_TS);
    let n = ts.flat_map(|&d| calls_targeting(call_t, d)).filter(|&c| caller_of(call_t, c).is_none()).count();
    if n > 0 {
        println!("# {n} calls/refs sit outside any function or test (beforeEach / describe body / module level) and are not counted above. Positions: `kenning callers`");
    }
}

struct TestSelection {
    rows: Vec<(String, EntityId)>,
    direct_count: usize,
    via_value: usize,
    wide: Vec<(EntityId, usize)>,
}

impl TestSelection {
    fn print_rows(&self, sym_t: &Table, paths: &Paths, limit: usize) {
        for (tag, e) in self.rows.iter().take(limit) {
            println!("  [{tag}] {}", fmt_sym(sym_t, paths, *e));
        }
        if self.rows.len() > limit {
            println!("  {}", omitted(self.rows.len(), limit));
        }
    }
}

fn select_tests(db: &Database, call_t: &Table, sym_t: &Table, paths: &Paths, defs: &[EntityId], follow_value: bool, changed: bool) -> TestSelection {
    // BFS 全層から is_test=1 だけ拾う (depth = 起点からの呼び出し距離)。
    let is_test = |e| {
        let sym = sym_t.entity(e);
        // is_test は cfg(test) の helper も含む。差分から実行する時は #[test] / #[…::test] に絞る。
        num(sym.get("is_test")) == 1 && (!changed || txt(sym.get("attrs")).split_whitespace()
            .any(|attr| attr.split('(').next().unwrap_or("").rsplit("::").next() == Some("test")))
    };
    let mut tests: Vec<(u32, EntityId)> = Vec::new();
    let (layers, via_value) = caller_bfs(db, call_t, sym_t, defs, follow_value);
    // 差分では編集したテスト自身も距離 0。起点は BFS の結果には含まれない。
    let roots = if changed { defs } else { &[] };
    for (i, layer) in std::iter::once(roots).chain(layers.iter().map(Vec::as_slice)).enumerate() {
        for &e in layer {
            if is_test(e) {
                tests.push((i as u32, e));
            }
        }
    }
    // 候補経由 = 確定では届かず、名前一致どまりの edge を通って届くテスト (trait 経由・受け手の型が
    // 分からない method 呼び)。確定だけを答えにすると agent がその穴を grep で埋めに行くので、同じ出力に並べる。
    let (cand, wide) = if follow_value { cand_only(db, call_t, sym_t, defs, &layers) } else { Default::default() };
    let mut cand: Vec<(u32, EntityId)> =
        cand.into_iter().filter(|&(e, _)| is_test(e)).map(|(e, h)| (h, e)).collect();
    let by_pos = |&(d, e): &(u32, EntityId)| {
        let er = sym_t.entity(e);
        (d, paths.get(&ref_of(er.get("file"))).cloned().unwrap_or_default(), num(er.get("line")), e)
    };
    tests.sort_by_key(by_pos);
    cand.sort_by_key(by_pos);
    let rows: Vec<(String, EntityId)> =
        tests.iter().map(|&(d, e)| (format!("d{d}"), e)).chain(cand.iter().map(|&(h, e)| (format!("c{h}"), e))).collect();
    TestSelection { rows, direct_count: tests.len(), via_value, wide }
}

/// `uncovered [facet...]` — どのテストからも静的に届かない fn / method (#8、`tests` の裏返し)。
/// 行カバレッジと違って実行は要らない。届くかは**候補 edge も数えて**判定する (名前一致どまりの呼び出し /
/// trait の宣言 → 実装 / 外部 trait の method → 自前の実装) ので、ここに出る物は「構造上届き得ない」= 強い主張。
/// 本命は `uncovered unsafe:1` (検証の光が当たっていない unsafe)。
pub fn cmd_uncovered(args: &[String]) {
    let o = parse_opts(args);
    let Some(db) = open_ro(&o.db) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);
    let SearchHits { hits, applied, .. } = search_hits(&db, &sym_t, &call_t, &paths, &o.pos, false);
    let (confirmed, any) = test_reach(&call_t, &sym_t);
    let (mut strong, mut cand_only, mut trait_impls) = (Vec::new(), Vec::new(), 0usize);
    for e in hits {
        let er = sym_t.entity(e);
        if !matches!(num(er.get("kind")), K_FN | K_METHOD) || num(er.get("is_test")) == 1 || confirmed.contains(&e) {
            continue;
        }
        if any.contains(&e) {
            cand_only.push(e);
        } else if num(er.get("trait_impl")) == 1 {
            trait_impls += 1; // Drop::drop / Display::fmt は名前で呼ばれない — 届いたかを決められない
        } else {
            strong.push(e);
        }
    }
    let filt = if applied.is_empty() { String::new() } else { format!("  [{}]", applied.join(" ")) };
    println!("# uncovered: {} sym — no test reaches them statically (candidate edges included){filt}", strong.len());
    print_sym_layer(&sym_t, &paths, &strong, o.limit, "");
    if !cand_only.is_empty() {
        println!("# reached only via candidate edges: {} sym (not via confirmed edges alone — check the path with [c1] of `tests <name>`)", cand_only.len());
        print_sym_layer(&sym_t, &paths, &cand_only, o.limit, "  ");
    }
    if trait_impls > 0 {
        println!("# not judged: {trait_impls} trait-impl methods (may be called implicitly / dynamically, so reachability cannot be decided. To see them: `search traitimpl:1 ...`)");
    }
    println!("# tests = #[test] / #[tokio::test] etc. A pub API may be called by tests in other crates (this covers this repo only)");
}

/// 全テストからの前方到達: (確定 edge だけで届く sym, 候補 edge も数えて届く sym)。
/// 候補 edge は `cand_callers` の向きを逆にした物 — callee_sym の無い呼び出しは同名の fn / method 全部へ
/// (`[external]` は trait 実装だけへ。`Drop::drop` は名前で呼べないので除く)、trait の宣言に確定した呼び出しは
/// その trait の実装へ。
pub(crate) fn test_reach(call_t: &Table, sym_t: &Table) -> (HashSet<EntityId>, HashSet<EntityId>) {
    let mut by_name: HashMap<(u32, String), Vec<EntityId>> = HashMap::new();
    let mut impls_of: HashMap<(String, String), Vec<EntityId>> = HashMap::new(); // (trait, method) → 実装
    let mut is_trait_impl: HashSet<EntityId> = HashSet::new();
    let mut no_self: HashSet<EntityId> = HashSet::new();
    let mut tests: Vec<EntityId> = Vec::new();
    let (other_syms, other_calls) = (non_rust_rows(sym_t), non_rust_rows(call_t));
    for e in sym_t.all().find().unwrap_or_default() {
        let er = sym_t.entity(e);
        if num(er.get("is_test")) == 1 {
            tests.push(e);
        }
        if !matches!(num(er.get("kind")), K_FN | K_METHOD) {
            continue;
        }
        if takes_no_self(sym_t, e) {
            no_self.insert(e);
        }
        let name = txt(er.get("name"));
        let tr = txt(er.get("impl_trait"));
        if !tr.is_empty() {
            if tr == "Drop" {
                continue;
            }
            is_trait_impl.insert(e);
            impls_of.entry((tr, name.clone())).or_default().push(e);
        }
        by_name.entry((other_syms.get(&e).copied().unwrap_or(LANG_RUST), name)).or_default().push(e);
    }
    let mut sure: HashMap<EntityId, Vec<EntityId>> = HashMap::new();
    let mut maybe: HashMap<EntityId, Vec<EntityId>> = HashMap::new();
    for c in call_t.all().find().unwrap_or_default() {
        let Some(caller) = caller_of(call_t, c) else { continue };
        let ce = call_t.entity(c);
        let target = ce.get("callee_sym");
        let lang = other_calls.get(&c).copied().unwrap_or(LANG_RUST);
        if lang != LANG_RUST {
            if num(ce.get("res")) == R_PENDING_VALUE { continue; }
            if let Some(Value::Ref(t)) = ce.get("value_sym") {
                maybe.entry(caller).or_default().push(t);
                continue;
            }
        }
        let name = txt(ce.get("callee"));
        match target {
            Some(Value::Ref(t)) => {
                sure.entry(caller).or_default().push(t);
                let te = sym_t.entity(t);
                if lang == LANG_RUST && txt(te.get("impl_trait")).is_empty()
                    && let Some(v) = impls_of.get(&(txt(te.get("container")), name))
                {
                    maybe.entry(caller).or_default().extend(v); // trait の宣言に確定 → 動的 dispatch の行き先
                }
            }
            _ => {
                let ext = num(ce.get("res")) == R_EXTERNAL;
                let method = is_method_syntax(call_t, c);
                if let Some(v) = by_name.get(&(lang, name)) {
                    maybe
                        .entry(caller)
                        .or_default()
                        .extend(v.iter().filter(|d| (!ext || is_trait_impl.contains(d)) && !(method && no_self.contains(d))));
                }
            }
        }
    }
    let walk = |with_maybe: bool| {
        let mut seen: HashSet<EntityId> = tests.iter().copied().collect();
        let mut stack = tests.clone();
        while let Some(s) = stack.pop() {
            let next = sure.get(&s).into_iter().flatten().chain(maybe.get(&s).into_iter().flatten().filter(|_| with_maybe));
            for &n in next {
                if seen.insert(n) {
                    stack.push(n);
                }
            }
        }
        seen
    };
    (walk(false), walk(true))
}

/// `path <from> <to>` — from が to を(推移的に)呼ぶ最短経路を 1 本 (前方 BFS)。
pub fn cmd_path(args: &[String]) {
    let o = parse_opts(args);
    let (Some(from), Some(to)) = (o.pos.first(), o.pos.get(1)) else {
        eprintln!("usage: kenning path <from> <to> [--db P]");
        return;
    };
    run_path(&o.db, from, to);
}

pub(crate) fn run_path(db_path: &str, from: &str, to: &str) {
    let Some(db) = open_ro(db_path) else { return };
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let paths = file_paths(&file_t);

    let srcs = defs_of(&sym_t, from, None);
    let tgts: HashSet<EntityId> = defs_of(&sym_t, to, None).into_iter().collect();
    if srcs.is_empty() || tgts.is_empty() {
        // どちらが無いのかを名指しし、callers と同じ typo 救済を出す (`(ok / X)` は読めなかった)。
        let missing: Vec<&str> = [(srcs.is_empty(), from), (tgts.is_empty(), to)].iter().filter(|(e, _)| *e).map(|(_, n)| *n).collect();
        println!("# not defined in the index: {}", missing.join(", "));
        for m in &missing {
            suggest_similar(&sym_t, &paths, m);
        }
        return;
    }
    // 多始点前方 BFS。parent で経路復元。始点が既に target ならそれ自身が経路。
    let mut parent: HashMap<EntityId, EntityId> = HashMap::new();
    let mut visited: HashSet<EntityId> = srcs.iter().copied().collect();
    let mut queue: std::collections::VecDeque<EntityId> = srcs.iter().copied().collect();
    let mut hit = srcs.iter().copied().find(|s| tgts.contains(s));
    let mut warm = false;
    while hit.is_none() {
        if !warm && visited.len() >= WARM_REACHED {
            warm_columns(&db, &[(&call_t, "caller")]);
            warm = true;
        }
        let Some(s) = queue.pop_front() else { break };
        for callee in direct_callees(&call_t, s) {
            if !visited.contains(&callee) {
                visited.insert(callee);
                parent.insert(callee, s);
                if tgts.contains(&callee) {
                    hit = Some(callee);
                    break;
                }
                queue.push_back(callee);
            }
        }
    }
    let Some(t) = hit else {
        println!("# {from} → {to}: no path over confirmed edges (one may exist via candidate/unresolved edges)");
        return;
    };
    // t から parent を遡って経路復元 → 反転。
    let mut chain = vec![t];
    let mut cur = t;
    while let Some(&p) = parent.get(&cur) {
        chain.push(p);
        cur = p;
    }
    chain.reverse();
    for (i, &e) in chain.iter().enumerate() {
        let er = sym_t.entity(e);
        let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
        println!("  {}{}\t{}:{}", if i == 0 { "" } else { "→ " }, sym_qual(&sym_t, e), path, num(er.get("line")));
    }
    println!("# {} hops (confirmed edges only, shortest)", chain.len() - 1);
    // 終点の名前が同名の定義を複数持つ (`park`) と、最短経路は最初の 1 つで止まる。実際にはそこから同名の
    // 定義へ委譲が続くこと (`Context::park` → `Driver::park` → `TimeDriver::park` → …) が多いので、終点から
    // 確定 edge で届く同名の定義を木で続けて出す (enum で振り分ける先は枝分かれ)。
    if tgts.len() > 1 {
        let mut seen: HashSet<EntityId> = chain.iter().copied().collect();
        let mut rows: Vec<(usize, EntityId)> = Vec::new();
        same_name_tree(&call_t, &tgts, t, 1, &mut seen, &mut rows);
        if !rows.is_empty() {
            for (d, e) in rows.iter().take(PATH_TAIL_MAX) {
                let er = sym_t.entity(*e);
                let path = paths.get(&ref_of(er.get("file"))).map(String::as_str).unwrap_or("?");
                println!("  {}→ {}\t{}:{}", "  ".repeat(*d), sym_qual(&sym_t, *e), path, num(er.get("line")));
            }
            let more = rows.len().saturating_sub(PATH_TAIL_MAX);
            println!(
                "# continued: from the end, {} delegations to same-named `{to}` definitions follow (confirmed edges; indent = depth, same indent = dispatch targets){}",
                rows.len(),
                if more > 0 { format!(". +{more} omitted") } else { String::new() }
            );
        }
    }
}

/// `path` の続きに出す同名の委譲の上限 (枝分かれが広い名前で出力を埋めない)。
pub(crate) const PATH_TAIL_MAX: usize = 32;

/// `s` が確定 edge で呼ぶ `tgts` (同名の定義) を深さ優先で積む (行きがけ順 = そのまま木の表示順)。
fn same_name_tree(call_t: &Table, tgts: &HashSet<EntityId>, s: EntityId, depth: usize, seen: &mut HashSet<EntityId>, out: &mut Vec<(usize, EntityId)>) {
    let mut next: Vec<EntityId> = direct_callees(call_t, s).into_iter().filter(|c| tgts.contains(c)).collect();
    next.sort();
    next.dedup();
    for c in next {
        if out.len() >= PATH_TAIL_MAX * 2 || !seen.insert(c) {
            continue;
        }
        out.push((depth, c));
        same_name_tree(call_t, tgts, c, depth + 1, seen, out);
    }
}

/// sym eid → "Container::name" (経路の compact ラベル)。
/// eid 0 = caller 無し = **関数の外 (item 直下のマクロ引数など)**。空欄で出すと読めないので明示する。
pub(crate) fn sym_qual(sym_t: &Table, eid: EntityId) -> String {
    if eid == 0 {
        return "(item level)".to_string();
    }
    let er = sym_t.entity(eid);
    let ct = txt(er.get("container"));
    let nm = txt(er.get("name"));
    if ct.is_empty() { nm } else { format!("{ct}::{nm}") }
}

/// 最初の一手用。定義を一意にしてから同じ db で前後 1 段と関連テストを引く。
pub fn cmd_context(args: &[String]) {
    let o = parse_opts_with_limit(args, 5);
    let Some(name) = o.pos.first() else {
        eprintln!("usage: kenning context <name> [container] [crate:X] [path:S] [--limit N] [--db P]");
        std::process::exit(2);
    };
    let Some(db) = open_ro(&o.db) else { std::process::exit(2) };
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let file_t = db.get_table("file").unwrap();
    let paths = file_paths(&file_t);
    let narrow = Narrow::parse(&o.pos[1..]);
    let defs = narrow.defs(&sym_t, &paths, name);
    if defs.is_empty() {
        println!("# \"{name}\" is not defined in the index{}.", narrow.describe());
        suggest_similar(&sym_t, &paths, name);
        return;
    }
    if defs.len() > 1 {
        println!("# \"{name}\" has {} same-named definitions. Narrow with a container (`-` = free fn), crate:X or path:S.", defs.len());
        print_syms(&sym_t, &paths, &defs, o.limit, true);
        return;
    }
    print_syms(&sym_t, &paths, &defs, o.limit, true);
    let d = defs[0];
    if num(sym_t.entity(d).get("lang")) != LANG_RUST {
        println!("# syntax-based, no compiler type information");
    }
    // 複数の呼び出し箇所は 1 定義にまとめる。位置は各シンボルの定義行。
    let group = |label: &str, syms: &HashSet<EntityId>| {
        println!("# {label}: {}", syms.len());
        print_sym_layer(&sym_t, &paths, &syms.iter().copied().collect::<Vec<_>>(), o.limit, "  ");
    };
    let callers: HashSet<_> = direct_callers(&call_t, d).into_iter().collect();
    group("confirmed callers", &callers);
    let candidates: HashSet<_> = cand_callers(&call_t, &sym_t, d).into_iter().filter(|e| !callers.contains(e)).collect();
    if !candidates.is_empty() {
        group("candidate callers", &candidates);
    }
    let CalleeCounts { resolved: callees, external, values } = callee_counts(&call_t, &sym_t, d);
    group("confirmed callees", &callees.into_keys().collect());
    print_values(&values, o.limit);
    print_external(&external, o.limit);
    let tests = select_tests(&db, &call_t, &sym_t, &paths, &defs, true, false);
    println!("# tests: {} [d] + {} [c] via candidates", tests.direct_count, tests.rows.len() - tests.direct_count);
    tests.print_rows(&sym_t, &paths, o.limit);
    print_wide(&sym_t, &tests.wide);
}
