//! full index の構築 (lock・容量見積り・作りかけの swap)。

use super::*;

// ─────────────────────────── index コマンド ───────────────────────────

/// index のエントリ。table の eid 予約はファイル数から見積もるが、symbol 密度が高い
/// プロジェクト (コンパイラ等) では過小になり枯渇し得る。その時は capacity を上げて自動リトライ
/// (tight-by-default で open を速く保ちつつ、外れ値でも落ちない)。
/// 書き終わりに enchudb の fault (容量満杯 / disk full で拒否された write) を検査する。
/// enchudb 0.23+ は entity 枠以外 (vocab / content / disk) の満杯を **panic でなく「拒否 + 計数」** にした。
/// 何もしないと欠けた index が黙って焼き上がるので、ここで panic して呼び側の capacity リトライ
/// (run_index の ×4) / 自己修復 (update_with_heal → full 再 index) に落とす。
pub(crate) fn assert_no_faults(db: &Database, phase: &str) {
    let eng = db.engine();
    let total = eng.fault_total();
    if total == 0 {
        return;
    }
    const KINDS: [FaultKind; 5] =
        [FaultKind::EntitySpace, FaultKind::ContentSpace, FaultKind::VocabSpace, FaultKind::ValueOutOfRange, FaultKind::DiskSpace];
    let detail: Vec<String> = KINDS
        .iter()
        .filter_map(|k| {
            let n = eng.fault_count(*k);
            (n > 0).then(|| format!("{}={n}", k.as_str()))
        })
        .collect();
    panic!("{phase}: enchudb rejected {total} writes ({}) → out of capacity", detail.join(", "));
}

/// full index (明示 `kenning index` / bake 用: 常に焼く)。自動経路は [`ensure_index`]。
pub fn run_index(dir: &str, path: &str, scip_path: Option<&str>) {
    index_locked(dir, path, scip_path, false);
}

/// 自動経路 (heal / 「index が無い」) 用の full index。別 process が同じ db を焼いている最中なら
/// 完了を待ち、その成果がこの repo の現行版ならそれを再利用して戻る (戻り値 false)。
/// Claude は kenning を並列に叩くので、v10 移行直後などに同じ db の heal が 3 本同時に走る —
/// 直列化しないと互いの作りかけ directory を消し合い、1 本しか答えを返さなかった (再現済み)。
/// 直列化するだけだと 3 回 full index するので、待った側は焼き直さない。
pub(crate) fn ensure_index(dir: &str, path: &str, scip_path: Option<&str>) -> bool {
    index_locked(dir, path, scip_path, true)
}

/// 戻り値 = 実際に焼いたか (false: 他 process の成果を再利用 / 失敗)。
pub(crate) fn index_locked(dir: &str, path: &str, scip_path: Option<&str>, reuse_if_waited: bool) -> bool {
    let dir = &abs_dir(dir);
    let lock = match IndexLock::acquire(path) {
        Ok(l) => Some(l),
        // lock file を置けない (cache dir が read-only 等) なら db も置けないので実害は無いが、
        // 直列化なしで進む理由は言っておく。
        Err(e) => {
            eprintln!("# ⚠ cannot take the index lock ({e}) → continuing without serialization");
            None
        }
    };
    if reuse_if_waited && lock.as_ref().is_some_and(|(_, waited)| *waited) && index_is_current(path, dir) {
        eprintln!("# the index we waited for is current for this repo → reusing it (no rebuild)");
        return false;
    }
    // full 再 index は SCIP facts を落とす (syn 層だけの db になる)。以前 bake 済みだと
    // `impact` / `callers` の精度が **黙って** 下がるので、焼き直しを促す。
    // (INDEX_VER を上げた日に自分で踏んだ穴: impact が 44 sym → 5 sym に落ちて原因が分からなくなる)
    let was_baked = scip_path.is_none() && was_baked_before(path);
    sweep_leftovers(path); // lock を握っている = 他に作成中の process は居ない = 残骸と断定できる
    let tmp = tmp_db_path(path);
    let mut cap_mult = 1u32;
    // vocab (文字列の hash 索引) は他の枠と別に広げる。entity 枠があふれた時に vocab まで 4 倍にすると、
    // 予約全域に slot が散る hash 索引はそのまま disk を食う (#15: bamiri で 872 MB)。
    let mut vocab_mult = 1u32;
    loop {
        // 予約枯渇 (enchudb の unwrap 失敗) を捕まえるため panic を握りつぶして試行。
        let r = catch_quiet(|| run_index_inner(dir, path, &tmp, scip_path, cap_mult, vocab_mult));
        // panic payload を人間可読に (握りつぶすと真因が消えるので必ず表示する)。
        let msg_of = |e: Box<dyn std::any::Any + Send>| -> String {
            e.downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "<non-string panic>".into())
        };
        match r {
            Ok(placed) => {
                if placed && was_baked {
                    eprintln!("# ⚠ re-index dropped the SCIP facts (was baked) → run `kenning bake` to restore precise mode");
                }
                return placed;
            }
            Err(e) if cap_mult < 64 && vocab_mult < 64 => {
                let msg = msg_of(e);
                let what = widen_after_failure(&msg, &mut cap_mult, &mut vocab_mult);
                eprintln!("# index failed ({msg}) → retrying with {what}");
            }
            Err(e) => {
                eprintln!("# index failed: still failing at capacity 64x ({dir}): {}", msg_of(e));
                wipe_db(&tmp); // 作りかけを残さない (本番 path は無傷のまま)
                return false;
            }
        }
    }
}

/// index 失敗の後、**あふれた枠だけ** 4 倍にする (戻り値 = 何を広げたかの表示)。vocab の満杯は fault の名前で
/// 分かる (`assert_no_faults` の内訳の表示名、または enchudb 0.30+ で `commit()` が返す
/// `WriteRejected(Fault(VocabSpace))` の unwrap panic = Debug 名)。それ以外 (entity 枠の枯渇 = enchudb の
/// panic 文) は entity 枠を広げる。
pub(crate) fn widen_after_failure(msg: &str, cap_mult: &mut u32, vocab_mult: &mut u32) -> String {
    let vocab = FaultKind::VocabSpace;
    if msg.contains(vocab.as_str()) || msg.contains(&format!("{vocab:?}")) {
        *vocab_mult *= 4;
        format!("vocab {vocab_mult}x")
    } else {
        *cap_mult *= 4;
        format!("capacity {cap_mult}x")
    }
}

/// この db が (再 index の前に) bake 済みだったか。meta の baked_at を見るだけ。
pub(crate) fn was_baked_before(path: &str) -> bool {
    Database::open_readonly(path).ok().and_then(|db| scip_stale_files(&db)).is_some()
}

/// 同じ db への full index を process 間で直列化する flock (`<db>.index.lock`)。
/// kernel が process 終了で解放するので、BakeLock と違って pid 残骸の回収は要らない。
/// Drop で解放 (panic / exit いずれでも外れる)。
pub(crate) struct IndexLock {
    _held: std::fs::File, // 生きている間 flock を保持する (読まない)
}

/// テスト用の合図: lock 待ちに入った db path (待ちに入る直前に積む)。sleep で「待ちに入ったはず」と
/// 見込むと、重い machine でスレッドが lock に届く前に手放して flaky になる。
#[cfg(test)]
pub(crate) static LOCK_WAITERS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl IndexLock {
    /// 取れるまで待つ。`.1` = 他 process が同じ db を焼いていて完了を待ったか。
    pub(crate) fn acquire(db_path: &str) -> std::io::Result<(IndexLock, bool)> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(index_lock_path(db_path))?;
        match f.try_lock() {
            Ok(()) => Ok((IndexLock { _held: f }, false)),
            Err(std::fs::TryLockError::WouldBlock) => {
                eprintln!("# another process is building this index → waiting for it ({db_path})");
                #[cfg(test)]
                LOCK_WAITERS.lock().unwrap().push(db_path.to_string());
                f.lock()?;
                Ok((IndexLock { _held: f }, true))
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

pub(crate) fn index_lock_path(db_path: &str) -> String {
    format!("{db_path}.index.lock")
}

/// index を焼く作業場 (`<db>.tmp-<pid>`)。完成してから [`swap_in`] で本番 path に rename する。
/// 本番 path に直接焼かないのは、(1) reader が作りかけの db を開いて `get_table().unwrap()` で
/// panic しない、(2) 途中で crash しても旧 index が残る、ため。
pub(crate) fn tmp_db_path(path: &str) -> String {
    format!("{path}.tmp-{}", std::process::id())
}

/// 差し替えで退避した旧 index (`<db>.old-<pid>`)。差し替え直後に消す。
pub(crate) fn old_db_path(path: &str) -> String {
    format!("{path}.old-{}", std::process::id())
}

/// `path` の index が `dir` の現行版か (meta の root と INDEX_VER が一致)。mtime 鮮度は見ない —
/// 直前まで他 process が焼いていた物なので、以後の通常の stale 判定に任せる。
pub(crate) fn index_is_current(path: &str, dir: &str) -> bool {
    Database::open_readonly(path)
        .ok()
        .and_then(|db| probe_meta(&db).ok())
        .is_some_and(|(root, _, ver)| root == dir && ver == INDEX_VER)
}

/// crash した process が残した `<db>.tmp-<pid>` / `<db>.old-<pid>` を回収する。
/// IndexLock 下で呼ぶこと (他に作成中の process が居ないと言えるのは lock を握っている時だけ)。
pub(crate) fn sweep_leftovers(path: &str) {
    let p = Path::new(path);
    let (Some(parent), Some(name)) = (p.parent(), p.file_name().and_then(|n| n.to_str())) else { return };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let Ok(rd) = std::fs::read_dir(parent) else { return };
    let (tmp_prefix, old_prefix) = (format!("{name}.tmp-"), format!("{name}.old-"));
    for e in rd.flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if n.starts_with(&tmp_prefix) || n.starts_with(&old_prefix) {
            eprintln!("# cleaned up a leftover partial build: {}", e.path().display());
            wipe_db(&e.path().to_string_lossy());
        }
    }
}

/// 作り終えた `tmp` を本番 `path` に差し替える。旧 index を退避 → tmp を本番へ、の rename 2 段で
/// 本番 path に作りかけが存在する瞬間を作らない。旧 index (v10 directory / v9 単一ファイル +
/// 隣置き sidecar) は差し替え後に回収する。戻り値 = 配置できたか。
///
/// 残る窓: reader が query の最中 (enchudb の遅延 open が segment を path で開く前) に差し替わると
/// その 1 query は失敗し得る。open 時に fd を確保する enchudb 側の変更でしか閉じない。
pub(crate) fn swap_in(tmp: &str, path: &str) -> bool {
    let old = old_db_path(path);
    let _ = std::fs::rename(path, &old); // 初回は無いので Err (無視)
    if let Err(e) = std::fs::rename(tmp, path) {
        eprintln!("# ⚠ cannot put the index in place ({tmp} → {path}): {e} → restoring the old index");
        let _ = std::fs::rename(&old, path);
        wipe_db(tmp);
        return false;
    }
    wipe_db(&old);
    remove_v9_sidecars(path);
    true
}

/// index 本体を消す。enchudb v10 の db は **directory** だが、旧 binary が残した v9 は
/// 「単一ファイル + 隣置き sidecar」なので両方剥がす (v9 の sidecar を残すと新 db の隣に
/// ゴミとして永久に居座る)。kenning 自身の sidecar (`.scip` / `.racfg.json` / `.time`) は消さない —
/// bake 済み facts は焼き直しで再利用する (heal_full_reindex の「.scip 再利用で精度維持」)。
pub(crate) fn wipe_db(path: &str) {
    let _ = std::fs::remove_dir_all(path); // v10: db は directory (中に sidecar も入る)
    let _ = std::fs::remove_file(path); // v9 以前: 単一ファイル
    remove_v9_sidecars(path);
}

pub(crate) fn remove_v9_sidecars(path: &str) {
    for ext in V9_SIDECAR_EXTS {
        let _ = std::fs::remove_file(format!("{path}.{ext}"));
    }
}

/// v9 以前が db の**隣**に置いていた enchudb sidecar の拡張子。v10 では db directory の
/// 中に入るので、v9 → v10 の焼き直し時に一度だけ回収する対象。
pub(crate) const V9_SIDECAR_EXTS: [&str; 7] = ["oplog", "lock", "schema", "tables", "eidmap", "vocabmap", "crc"];

/// `tmp` に焼いて最後に `path` へ差し替える。戻り値 = 配置できたか。
pub(crate) fn run_index_inner(dir: &str, path: &str, tmp: &str, scip_path: Option<&str>, cap_mult: u32, vocab_mult: u32) -> bool {
    wipe_db(tmp); // 前 loop (capacity 不足で panic) の作りかけ

    if !quiet() {
        eprintln!("=== kenning index: {} → {} ===", dir, path);
        if let Some(sp) = scip_path {
            eprintln!("(SCIP precise resolution: {})", sp);
        }
    }
    let t_all = Instant::now();

    // built_at は index の **開始**時刻 (完了時刻ではない)。完了時刻を焼くと、index 中に別プロセスが
    // 編集したファイルが「mtime < built_at」に収まり、以後の mtime ベース stale 判定を**永久に**
    // すり抜ける (#13: シンボルの同定は正しいのに行番号だけ 1 週間古い、の正体)。開始時刻なら
    // 最悪 1 回だけ余分な増分 update が走るだけで自己修復する。
    let started_at = now_secs();

    // eid 予約は実データ規模 (ファイル数) から見積もる。過剰予約はファイルを太らせ open を遅くする。
    // growable なので不足したら enchudb が伸ばす (build 時コストのみ)。ref は --scip 時のみ大きく。
    // cap_mult は枯渇リトライ時に上がる (1 → 4 → 16 → 64)。file 数は不変なので掛けない。
    let mut ws = walk_index_set(dir); // 1 回だけ walk (見積りと本走査で共用)
    let mut code = ws.rs;
    let rust_count = code.len();
    ws.text.retain(|p| {
        if has_symbols(lang_of(p)) { code.push(p.clone()); false } else { true }
    });
    let n_files_est = code.len().max(1) as u32;
    let n_text_est = ws.text.len() as u32;
    // file 数だけの見積りは「少数の巨大 file」で外れる (ravn: 46 files / 160k 行 / 41,792 call で
    // 32,768 を枯渇 → 4x で焼き直し = full index 2 回)。コードの総 byte でも見積もり、大きい方を取る。
    // 実測 (6 repo): call ≤ 10.4/KB、sym ≤ 1.3/KB、impl ≤ 0.3/KB → 余裕 2 倍強。
    let code_kb = (code.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum::<u64>() / 1024) as u32;
    let file_cap = ((n_files_est + n_text_est) * 2).max(1_024);
    let dir_cap = (ws.dirs.len() as u32 * 2).max(256);
    let sym_cap = (n_files_est * 64).max(code_kb * 3).max(8_192) * cap_mult; // enchudb 実測 ~17 sym/file、余裕 64
    let call_cap = (n_files_est * 400).max(code_kb * 24).max(32_768) * cap_mult; // 実測 ~154 call/file、余裕 400
    let ref_cap = if scip_path.is_some() { (n_files_est * 400).max(code_kb * 24).max(32_768) * cap_mult } else { 1_024 };
    let impl_cap = (n_files_est * 16).max(code_kb).max(1_024) * cap_mult; // impl Trait for Type edge
    let extref_cap = if scip_path.is_some() { (n_files_est * 100).max(8_192) * cap_mult } else { 1_024 };
    let export_cap = (code_kb * 8).max(1_024) * cap_mult; // `export { .. }` と別名の import 1 名前 = 1 行
    let field_cap = sym_cap; // field 数は定義数と同程度
    let max_entities = (file_cap + dir_cap + sym_cap + call_cap + ref_cap + impl_cap + extref_cap + field_cap * 2 + export_cap) * 11 / 10; // +10% 余白
    // vocab の語数 (文字列の種類) は entity 数と比例しない。enchudb 既定の max_entities × 16 は実需の数百倍で、
    // hash 索引は予約全域に slot が散るので予約 ≒ disk 消費になる (#15、充填 0.2〜0.6%)。実測の語数は
    // call-site の 0.4〜0.7 倍 (4 repo) — call 枠 (実数の ~2.6 倍で見積もり済み) + 定義・file・外部 symbol の名前で
    // 足りる。余りは増分 update で増える語 (vocab は回収しない) の分。満杯は fault → ここの vocab_mult か、
    // update なら heal の full 再 index に落ちる。
    let vocab_max = (call_cap + sym_cap * 4 + file_cap + dir_cap + extref_cap).saturating_mul(vocab_mult);
    let opts = GrowableOptions { max_entities, vocab_max_entries: Some(vocab_max), ..Default::default() };
    let mut db = Database::create_growable_with(tmp, opts).unwrap();
    // meta / dir は毎クエリの鮮度確認で `all()` する小さい表なので **先に** 作る (eid 空間の先頭に置く)。
    // enchudb の `all()` は表の代表列を eid 0 から その表の末尾まで舐める (O(表の位置)) ので、大きい表の
    // 後ろに置くと 1 行の meta でも数十万セルを舐めていた (enchudb の repo で 1 回 ~0.5ms × meta 3 回 + dir)。
    // 自己記述メタ (1 行): どの root をいつ index したか。staleness 警告と `update <db>` に使う。
    db.table("meta")
        .tag("root") // index した絶対 dir
        .number("built_at") // index 時刻 (unix 秒)
        .number("nfiles")
        .number("ver") // INDEX_VER (意味論の版。違えば増分せず full 再 index)
        .number("baked_at") // SCIP bake 時刻 (0 = 未 bake)。freshness 2層の SCIP 側
        .number("bake_peak_mb") // 前回 bake の peak RSS (次回ゲートの見積り)
        .number("upd_since_bake") // bake 後に増分 update したファイル数 (閾値で bake 推奨)
        .with_capacity(16)
        .build()
        .unwrap();
    // walk で通過した dir (root 含む)。鮮度判定の dir ゲート用 — dir の mtime は直下 entry の増減 /
    // rename で動くので、全既知 dir が index 時刻より古ければ file の集合は不変と言える (fs_gate)。
    db.table("dir").tag("path").with_capacity(dir_cap).build().unwrap();
    db.table("file")
        .tag("path")
        .tag("crate_")
        .number("lang")
        .number("loc")
        .number("hash") // 内容 fingerprint (増分 index の変更検知)
        .tag("gated_mods") // cfg_not_*! の中で宣言した子 module (空白区切り、`name` / `name@path`)
        .tag("cond_mods") // #[cfg(..)] 付きで宣言した子 module (同上)
        .tag("mod_names") // 宣言した子 module の名前 (#[path] で file 名と違っても repo の内側の名前)
        .tag("cfg_uses") // cfg 付きの use が持ってくる名前 (空白区切り、`name@出どころ`)
        .with_capacity(file_cap)
        .build()
        .unwrap();
    db.table("sym")
        .tag("name")
        .number("lang")
        .number("kind")
        .number("vis")
        .number("is_async")
        .number("is_test")
        .number("trait_impl")
        .number("unsafety") // UNSAFE_NAMES (fn / method だけ)
        .number("recv") // RECV_NAMES (fn / method だけ)
        .ref_to("file", "file")
        .tag("module")
        .tag("crate_")
        .tag("container")
        .tag("symbol") // SCIP グローバル一意 symbol (無指定なら "")。cross-file 同一性の鍵
        .tag("sig") // fn/method のシグネチャ 1 行 (hover 相当。他 kind は "")
        .tag("ret_ty") // 戻り値の型 (TyRef)。受け手の連鎖 `x.a().b()` をたどる材料
        .tag("ret_root")
        .tag("ret_arg")
        .tag("ret_arg_root")
        .tag("impl_trait") // trait 実装の method ならその trait (確定先を trait の宣言に揃える)
        .tag("impl_trait_root")
        .number("impl_blanket") // 型引数を含む型への trait 実装 (method 呼びでも確定先は trait の宣言)
        .number("gated") // cfg_not_*! の中の定義 (代用品。確定先にしない)
        .number("cond") // cfg 付きの定義 (別の file からは確定しない)
        .tag("attrs") // 正規化済み属性 (`allow(dead_code) inline`)。facet `attr:` の材料
        .tag("doc") // doc コメント 1 行目 (無ければ ""。def/outline で sig と並べて出す)
        .number("line")
        .number("end_line") // item 終端行 (`read` の切り出し下端。旧 index は 0 = 開始行のみ)
        .with_capacity(sym_cap)
        .build()
        .unwrap();
    db.table("call")
        // **列順に意味がある**: enchudb の `.all()` は先頭列の index を走査するので、値が無い行は
        // 全走査から消える。item 直下の参照 (caller 無し) を落とさないよう、常に値がある callee を先頭に。
        .tag("callee")            // 単純名 (text fallback / 表示用)
        .number("lang")
        .ref_to("caller", "sym")  // 呼び出し元 sym (item 直下は未 set)
        .ref_to("callee_sym", "sym") // 解決先 sym (未解決なら未 set = Null)
        .ref_to("value_sym", "sym") // 値の参照先。直接呼び出しの callee_sym とは別
        .number("res")            // 信頼度 (R_UNRESOLVED..R_EXTERNAL)
        .tag("qual")              // 修飾 (Type::/mod::。無ければ "")。増分の再解決用に永続化
        .number("is_method")      // x.f() 形式か。同上
        .tag("recv_ty")           // 受け手の型の手掛かり (Recv)。増分の再解決用に永続化
        .tag("recv_fn")
        .number("recv_try")
        .tag("recv_root")
        .tag("qual_root")
        .tag("recv_chain") // 受け手の連鎖の手順 (`f:cfg m:searcher ?`)
        .number("has_chain") // 連鎖あり = 増分 update で型の変化に追従して解き直す対象
        .ref_to("file", "file")
        .number("line")
        .with_capacity(call_cap)
        .build()
        .unwrap();
    // 全参照 edge (SCIP occurrence)。who-calls の上位互換 = find-all-refs。
    db.table("ref")
        .ref_to("symbol_sym", "sym") // 参照先の workspace sym
        .ref_to("file", "file")
        .number("line")
        .number("col")
        .number("role") // SCIP symbol_roles bit (1=def 2=import 4=write 8=read)
        .with_capacity(ref_cap)
        .build()
        .unwrap();
    // 外部 crate への参照 (SCIP occurrence のうち workspace 外・std 以外)。cross-repo refs の鍵:
    // SCIP symbol はグローバル一意 (crate+version) なので、別 repo の db の sym.symbol と突き合わせると
    // 「この repo が enchudb::X をどこで使うか」が repo を跨いで精密に出る (`across`)。
    db.table("extref")
        .tag("symbol") // 外部シンボルのグローバル一意文字列
        .ref_to("file", "file")
        .number("line")
        .number("col")
        .number("role")
        .with_capacity(extref_cap)
        .build()
        .unwrap();
    // impl Trait for Type edge (go-to-implementation)。file 別 = 増分 update で purge/再挿入。
    db.table("impl")
        .tag("trait_name")
        .tag("type_name")
        .number("for_all") // `impl<R: Buf> BufExt for R` (拡張 trait の形)
        .ref_to("file", "file")
        .number("line")
        .with_capacity(impl_cap)
        .build()
        .unwrap();
    // struct field の型 (受け手の連鎖 `self.cfg.run()` をたどる材料)。file 別 = 増分 update で purge/再挿入。
    // member = TS の class / interface の member・戻り値・継承元の型 (受け手の型をたどる材料)。Rust の解決と混ぜない。
    for name in ["field", "member"] {
        db.table(name)
            .tag("strukt")
            .tag("name")
            .tag("ty")
            .tag("root")
            .tag("arg")
            .tag("arg_root")
            .ref_to("file", "file")
            .with_capacity(field_cap)
            .build()
            .unwrap();
    }
    // TS の宣言に付かない export (`export { a as b } from`、`export *`、default)。file 別 = 増分で purge/再挿入。
    db.table("export")
        .tag("exported")
        .tag("local")
        .tag("module")
        .ref_to("file", "file")
        .with_capacity(export_cap)
        .build()
        .unwrap();

    let file_t = db.get_table("file").unwrap();
    let dir_t = db.get_table("dir").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let call_t = db.get_table("call").unwrap();
    let ref_t = db.get_table("ref").unwrap();

    let mut n_files = 0u64;
    let mut n_skip = 0u64;
    let mut acc = Acc::default();
    // SCIP があれば pass1 の前にロード (sym の symbol タグ付けに使う)。
    if let Some(sp) = scip_path {
        acc.scip = Some(Scip::load(sp, dir));
    }
    let t = Instant::now();

    // ── pass1: 全ファイルを歩いて sym を挿入 + call-site を deferred 収集 ──
    //    parse は worker で並列 (facts の中間表現に落とす)、挿入は eid の採番順 = walk 順を保つため main で逐次。
    for batch in code.chunks(PARSE_BATCH) {
        for (p, facts) in batch.iter().zip(extract_parallel(batch)) {
            match facts {
                Some(facts) => {
                    n_skip += facts.unparsed as u64;
                    insert_file_facts(&file_t, &sym_t, &mut acc, dir, &p.to_string_lossy(), facts);
                    n_files += 1;
                }
                None => n_skip += 1,
            }
        }
    }
    // ── pass1b: その他のテキストを file 表に載せる (sym 無し = `text` の対象が増えるだけ) ──
    let mut n_text = 0u64;
    for p in &ws.text {
        let Some(src) = read_text_file(p) else { continue };
        index_text_file(&file_t, &mut acc, &p.to_string_lossy(), &src);
        n_text += 1;
    }
    store_dirs(&dir_t, &ws.dirs);
    let n_sym = sym_t.all().count().unwrap() as u64;
    let parse_el = t.elapsed();

    // ── pass2: callee を解決して call を挿入。SCIP があれば位置 join、無ければ syn ヒューリ ──
    let t2 = Instant::now();
    let mut res_counts = [0u64; RES_NAMES.len()]; // [unresolved, unique, qualified, ambiguous, value-ref]
    let mut scip_ws = 0u64; // SCIP occurrence が workspace 定義に確定
    let mut scip_external = 0u64; // SCIP は symbol を知ってるが自 index 外 (std/dep)
    let mut syn_recovered = 0u64; // SCIP 沈黙 (no-occ) を syn ヒューリで拾った数
    let diag = std::env::var_os("KENNING_DIAG_NOOCC").is_some();
    let mut d_nodoc = 0u64; // no-occ かつ SCIP に doc 自体が無い (test-helper/例外ファイル)
    let mut d_indoc = 0u64; // no-occ だが doc はある = 位置ズレ (macro/closure 等)
    let mut d_indoc_method = 0u64;
    let mut d_sameline = 0u64; // 同じ行に occurrence はある = 列の対応ズレ (join の取りこぼし) // うち method 呼び (x.f())
    let mut d_samples: Vec<String> = Vec::new();
    if let Some(ft) = db.get_table("field") {
        insert_fields(&ft, &acc.fields);
    }
    let export_t = db.get_table("export").unwrap();
    languages::insert_exports(&export_t, &acc.exports);
    let member_t = db.get_table("member").unwrap();
    insert_fields(&member_t, &acc.members);
    let field_types = {
        let mut m = FieldTypes::new();
        for (_, f) in &acc.fields {
            m.entry((f.strukt.clone(), f.name.clone())).or_default().push(f.ty.clone());
        }
        m
    };
    let for_all: HashSet<String> = acc.impls.iter().filter(|i| i.for_all).map(|i| i.trait_name.clone()).collect();
    let rz = Resolver::new(&acc.defs, &file_t, &sym_t, &export_t, &member_t, field_types, for_all);
    for cs in &acc.pending {
        if cs.lang == LANG_RUST && (cs.as_value || cs.in_macro) && !acc.defs.contains_key(&cs.name) {
            continue; // 定義表に無い名前 = 局所変数 / 外部。call 表をノイズで膨らませない
        }
        let (target, res) = if cs.lang != LANG_RUST {
            resolve_call(cs, &rz)
        } else if cs.in_macro {
            (None, R_MACRO) // 字句走査の当て推量 → SCIP があっても確定させない
        } else if cs.as_value {
            // 値として渡しただけ = 呼ぶのは渡した先。SCIP が参照を知っていても **call として確定させない**
            // (「確実 = 誤りなし」を守る)。使われているかは候補として見える。
            (None, R_VALUE)
        } else if let Some(scip) = &acc.scip {
            match scip.symbol_at(&cs.rel_path, cs.line, cs.col) {
                Some(sym) => match acc.sym_by_symbol.get(sym) {
                    Some(&AMBIGUOUS_SYMBOL) => {
                        // symbol がターゲット間で衝突 → どの定義か決められない。syn の規準に落とす。
                        let (t, r) = resolve_call(cs, &rz);
                        (t, r)
                    }
                    Some(&eid) => {
                        scip_ws += 1;
                        (Some(eid), R_UNIQUE) // workspace の定義に確定
                    }
                    // 定義が bake 後に変わった file にある = repo の中。位置は使えないので syn の規準で解く
                    None if scip.stale_defs.contains(sym) => resolve_call(cs, &rz),
                    None => {
                        scip_external += 1;
                        (None, R_EXTERNAL) // std/dep/macro (SCIP は知ってるが自 index に無い)
                    }
                },
                // SCIP がこの位置に occurrence を出さない = 主に cfg 非活性コード
                // (syn は cfg-blind に全ブランチを parse するが RA は活性 cfg のみ解析) や
                // macro 生成領域。SCIP は沈黙なので syn ヒューリで best-effort 解決を試みる。
                None => {
                    if diag {
                        if scip.has_doc(&cs.rel_path) {
                            d_indoc += 1;
                            // 同じ行に occurrence はあるか = RA がこの行を見てはいるか。
                            // 実測では **別トークン** の occurrence (assert_eq / Ok / Some) だけがあり、
                            // method の解決が無い = RA の型推論がその body に届いていない形が多い。
                            if (0..COL_PROBE).any(|c| scip.symbol_at(&cs.rel_path, cs.line, c).is_some()) {
                                d_sameline += 1;
                            }
                            if cs.is_method {
                                d_indoc_method += 1;
                            }
                            if d_samples.len() < 25 {
                                d_samples.push(format!(
                                    "  {}:{}:{} {}{}{}",
                                    cs.rel_path, cs.line, cs.col,
                                    if cs.is_method { "." } else { "" },
                                    cs.name,
                                    cs.qualifier.as_ref().map(|q| format!(" (qual={})", q)).unwrap_or_default(),
                                ));
                            }
                        } else {
                            d_nodoc += 1;
                        }
                    }
                    let (t, r) = resolve_call(cs, &rz);
                    if t.is_some() {
                        syn_recovered += 1;
                    }
                    (t, r)
                }
            }
        } else {
            resolve_call(cs, &rz)
        };
        if res != R_PENDING_VALUE { res_counts[res as usize] += 1; }
        do_insert_call(&call_t, cs, target, res);
    }
    if diag {
        eprintln!(
            "[DIAG] no-occ breakdown: no-doc={} / in-doc={} (method={}, path/fn={}, other occ on same line={}) | syn recovered={}",
            d_nodoc, d_indoc, d_indoc_method, d_indoc - d_indoc_method, d_sameline, syn_recovered
        );
        eprintln!("[DIAG] in-doc no-occ samples:");
        for s in &d_samples {
            eprintln!("{}", s);
        }
    }
    let resolve_el = t2.elapsed();
    let resolved = res_counts[R_UNIQUE as usize] + res_counts[R_QUALIFIED as usize] + res_counts[R_TYPED as usize];

    // 率の分母は **外部呼び出しを除いた repo 内 call-site**。std/dep への呼び出しは index に
    // 定義が無く解決不能なので、混ぜると corpus の外部依存率を精度として報告してしまう。
    let n_ext = res_counts[R_EXTERNAL as usize];
    let n_call: u64 = res_counts.iter().sum();
    let n_local = n_call - n_ext;
    let pct = pct_of(resolved as usize, n_local as usize);
    if !quiet() {
        eprintln!(
            "indexed: {} files (+{} text) / {} symbols / {} call-sites (parse {:?} + resolve {:?}, {} parse-skip)",
            n_files, n_text, n_sym, n_call, parse_el, resolve_el, n_skip
        );
        if code.len() > rust_count {
            eprintln!("resolve[mixed]: {n_local} in-repo calls, {resolved} confirmed ({pct:.1}%), {n_ext} external. TypeScript / Swift use syntax only");
        } else if acc.scip.is_some() {
            eprintln!(
                "resolve[SCIP]: {} in-repo calls, {} confirmed ({pct:.1}%) = SCIP {} + syn recovered {} (best-effort for inactive cfg / SCIP silence) — external/std {} (SCIP-identified {}), unresolved {}",
                n_local,
                resolved,
                scip_ws,
                syn_recovered,
                n_ext,
                scip_external,
                res_counts[R_UNRESOLVED as usize],
            );
        } else {
            eprintln!(
                "resolve[syn]: {} in-repo calls, {} confirmed ({pct:.1}%) — unique {} / qualified {} / ambiguous {} / external {}",
                n_local,
                resolved,
                res_counts[R_UNIQUE as usize],
                res_counts[R_QUALIFIED as usize],
                res_counts[R_AMBIG as usize],
                res_counts[R_EXTERNAL as usize],
            );
        }
    }

    // ── ref-ingest: SCIP の全 occurrence を workspace sym への参照 edge にする (find-all-refs) ──
    if let Some(scip) = &acc.scip {
        let t3 = Instant::now();
        let extref_t = db.get_table("extref").unwrap();
        let mut n_ref = 0u64;
        let mut n_ext = 0u64;
        for o in &scip.occ {
            let Some(&file_eid) = acc.file_by_rel.get(&o.rel_path) else { continue };
            match acc.sym_by_symbol.get(&o.symbol) {
                Some(&AMBIGUOUS_SYMBOL) => {} // 衝突した symbol の参照はどの定義の物か決められない → 記録しない
                Some(&sym_eid) => {
                    ref_t
                        .insert()
                        .set("symbol_sym", Value::Ref(sym_eid))
                        .set("file", Value::Ref(file_eid))
                        .set("line", o.line0 + 1) // 1-indexed に揃える
                        .set("col", o.col0)
                        .set("role", o.roles as u32)
                        .commit()
                        .unwrap();
                    n_ref += 1;
                }
                None => {
                    // 外部シンボル: std/toolchain と local は捨て、dep crate への参照だけ残す
                    // (cross-repo `across` の材料。std を入れると数十万行のノイズになる)。
                    // bake 後に変わった file で定義された symbol は repo の中 (外部 crate の参照ではない)。
                    if o.symbol.contains("https://github.com/rust-lang/rust/library") || o.symbol.starts_with("local ") || scip.stale_defs.contains(&o.symbol) {
                        continue;
                    }
                    extref_t
                        .insert()
                        .set("symbol", o.symbol.as_str())
                        .set("file", Value::Ref(file_eid))
                        .set("line", o.line0 + 1)
                        .set("col", o.col0)
                        .set("role", o.roles as u32)
                        .commit()
                        .unwrap();
                    n_ext += 1;
                }
            }
        }
        if !quiet() {
            eprintln!("ref: {} workspace refs + {} external crate refs (extref) turned into edges ({:?})", n_ref, n_ext, t3.elapsed());
        }
    }

    // ── impl edge を焼く (impl Trait for Type)。go-to-implementation 用。 ──
    let impl_t = db.get_table("impl").unwrap();
    for ie in &acc.impls {
        impl_t
            .insert()
            .set("trait_name", ie.trait_name.as_str())
            .set("type_name", ie.type_name.as_str())
            .set("for_all", ie.for_all as u32)
            .set("file", Value::Ref(ie.file))
            .set("line", ie.line)
            .commit()
            .unwrap();
    }
    if !quiet() {
        eprintln!("impl: {} impl Trait for Type edges", acc.impls.len());
    }

    // 自己記述メタを焼く (root は絶対パスに正規化して、cwd に依らず update/staleness を効かせる)。
    let meta_t = db.get_table("meta").unwrap();
    let root_abs = abs_dir(dir);
    let mut ins = meta_t
        .insert()
        .set("root", root_abs.as_str())
        .set("built_at", started_at) // index 開始時刻 (理由は started_at の定義箇所)
        .set("nfiles", n_files as u32)
        .set("ver", INDEX_VER);
    // SCIP を食ったならこの index は baked。時刻は .scip の mtime (= RA が facts を生成した時) —
    // heal/移行の再 index で bake スタンプが消えないように (bake コマンド自身は後で now に上書き)。
    if let Some(sp) = scip_path
        && let Some(t) = std::fs::metadata(sp)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        {
            // 捨てた doc の分だけ「bake 後の変更」として積む (自動 bake が焼き直す)。記録の無い旧版の
            // bake は全部捨てているので、閾値まで積んで確実に焼き直させる。
            let stale = acc.scip.as_ref().map(|s| if s.unverified { s.stale_docs.max(SCIP_STALE_FILES) } else { s.stale_docs }).unwrap_or(0);
            ins = ins.set("baked_at", t.as_secs() as u32).set("upd_since_bake", stale);
        }
    ins.commit().unwrap();

    assert_no_faults(&db, "index"); // 拒否された write があれば capacity ×4 で焼き直し
    let t_fin = Instant::now();
    // finish_with_oplog (consumer thread + 256MB oplog の concurrent 化) は要らない — index は single-writer で、
    // 以後は open (standalone) / open_readonly しか使わない。Drop が schema と sidecar を 1 回 persist する。
    drop(db);
    let fin_el = t_fin.elapsed();

    let t_swap = Instant::now();
    if !swap_in(tmp, path) {
        return false;
    }
    if quiet() {
        eprintln!("# full index done: {n_files} files (+{n_text} text) / {n_sym} symbols / {pct:.1}% resolved ({:.2?})", t_all.elapsed());
    } else {
        eprintln!(
            "(index breakdown: parse+insert {parse_el:?} / finish+drop {fin_el:?} / place {:?} / total {:?})",
            t_swap.elapsed(),
            t_all.elapsed()
        );
        eprintln!("db real disk: {:.1} MB", real_bytes(Path::new(path)) as f64 / 1_048_576.0);
        eprintln!("\nnext: `kenning def <name>` / `callers <name>` / `search kind:fn vis:pub`");
    }
    true
}
