# kenning

**Rust・TypeScript / TSX・Swift のコード検索 — AI コーディングエージェント向けに設計。**
[English README](README.md)

*[kenning](https://en.wikipedia.org/wiki/Kenning) は、概念を凝縮した短い名前に畳む
古ノルド語の技法 — 海を「鯨の道 (whale-road)」と呼ぶような。このツールはそれをコード
ベースに対してやる: コールグラフ全体を、エージェントが実際に必要とする数行に圧縮する。
"ken"（＝知りうる範囲）の意味も含んでいる。*

`kenning` は、エージェント（や人間）がコードベースを探索するときに実際に問う質問 —
*誰がこれを呼ぶ? 変えたら何が壊れる? どの型がこの trait を実装している?* — に、
ミリ秒で答える。事前に焼いた fact データベースから。常駐する language server も、
ギガ単位の RAM も、index の儀式も要らない。

```bash
cd your-rust-repo
kenning callers finish_with_oplog     # これだけ — index は初回クエリで自分で建つ
```

## TypeScript と Swift

混在リポジトリでも、単独の TypeScript プロジェクトや Swift パッケージでも同じコマンドを使える。
Node や Swift のインストールは不要。

```bash
kenning context Home lang:ts
kenning callers Hero lang:ts
kenning callers ContentView::refresh lang:swift --audit
kenning read ContentView::body lang:swift --max-lines 40
kenning text refresh lang:swift
```

`.ts`・`.tsx`・`.mts`・`.cts`・`.swift` の定義と呼び出しを Tree-sitter で抽出する。
構文と import を手掛かりに解決し、受け手の型やオーバーロードを決められない呼び出しは候補に残す。
`items.map(save)`・`onClick={save}`・`Button(action: save)` などの関数の受け渡しは `[value-ref]` 候補として表示する。
`callers --audit` を使うと、索引対象のソース内で単語が一致した残りの行も `[text]` で確認できる。
言語ごとに呼び出しを追跡し、同名の定義は `lang:rust`・`lang:ts`・`lang:swift` で絞れる。
詳しくは [言語別の対応範囲](docs/GUIDE.md#language-support) を参照。以下の syn と rust-analyzer による解析・実測は Rust が対象。

## なぜ

AI コーディングエージェントは `grep` ＋ファイル通読でコードを探索する。動くが、token を
焼く: 「X を変えたら何が壊れる?」は grep とファイル読みの再帰的な連鎖になる — 1 問で
数百回の tool 呼び出し（enchudb で 1,322 回、下記で実測）。kenning の `impact` は事前に
焼いたグラフから 1 レスポンスで答える: ベンチ corpus 全体で **32–74× 少ないバイト**、
そして問いが深いほど差が広がる。

古典的な精密解は language server だが、rust-analyzer は 1 問ずつ答えるために複数 GB の
RSS で常駐する。一方でエージェントはバースト的に、多数の repo から、しばしばそのメモリが
存在しない SSH 先のマシンで問う。

`kenning` は第三の道を採る — Meta の Glean や Google の Kythe と同じ形を、ローカルの
単一バイナリまで縮小したもの:

1. **Parse**: 全 `.rs` を `syn` でパース（速い・cfg 非依存・ビルド不要）→ symbol /
   call-site / impl を、埋め込み faceted データベース
   ([enchudb](https://github.com/Mutafika/enchudb)) の行にする。
2. **Bake**（任意・コマンド一発）: rust-analyzer を*一度だけ*バッチコンパイラとして走らせ
   （`kenning bake`）、その SCIP 出力を取り込んで syn の fact と位置 join する。call 解決が
   rust-analyzer とちょうど同じ正確さになる — そして rust-analyzer は終了する。
3. **Serve**: fact DB から µs でクエリに答える。全列が自動 index されるので、faceted な
   連言（`kind:method vis:pub container:Engine calls:unwrap`）は scan でなくバケット交差。

index は自己維持する: 古いファイルは毎クエリで検出され（0.8–4.4 ms の stat-walk）増分再 index
される（1 file の編集で 5–21 ms）ので、答えが黙って古くなることはない。

## インストール

```bash
cargo install --git https://github.com/Mutafika/kenning --locked
```

これでインストールは全部 — ストレージエンジン
[enchudb](https://github.com/Mutafika/enchudb) は pin された git 依存として一緒に入る
（`--locked` で依存を全部テスト済みの版に固定する）。
精密モード（`bake`）を使うなら rust-analyzer も用意する
（`rustup component add rust-analyzer`）。

ビルドには Rust 1.89 以上と Tree-sitter の文法をコンパイルする C コンパイラが必要。macOS (arm64) と Linux (Ubuntu, arm64) で確認済み、CI も両方で回している。
Windows は未確認。

ディストリの Rust でも入る — Ubuntu 26.04 なら `sudo apt install cargo build-essential` でビルド環境が揃う。
ただし rustup と違って `~/.cargo/bin` を `PATH` に入れないので、
`export PATH="$HOME/.cargo/bin:$PATH"` を足すか `~/.cargo/bin/kenning` で呼ぶ。

### AI agent から使う

この repo の短い [CLAUDE.md](CLAUDE.md)（~2 KB）を、作業する repo の agent 向け指示
（`CLAUDE.md`、`AGENTS.md` など）に貼るだけ。agent は repo で `kenning <command>` を打ち、index は
勝手に作られて更新される。短いまま使う — 実 agent の A/B では 1.5 KB の案内が 15 KB の全文に勝った（下記）。

グローバル git 設定で GitHub の HTTPS URL を SSH に書き換えている場合
（`url."git@github.com:".insteadOf https://github.com/`、わりと一般的）、cargo 内蔵の
libgit2 が書き換え後の URL を認証できず、enchudb の fetch が *"no authentication methods
succeeded"* で落ちる。fetch を git CLI に委譲すれば書き換えも ssh key もそのまま通る:

```bash
CARGO_NET_GIT_FETCH_WITH_CLI=true cargo install --git https://github.com/Mutafika/kenning --locked
```

kenning と enchudb を並べて開発する場合は、両方を横に checkout して
`.cargo/config.toml` で依存をローカルの checkout に向ける:

```toml
[patch."https://github.com/Mutafika/enchudb"]
enchudb = { path = "../enchudb" }
enchudb-oplog = { path = "../enchudb/crates/enchudb-oplog" }
```

## コマンド

```
kenning def     <name> [path:S]     定義 + シグネチャ + doc 1 行目 (hover 相当)
                                    (<name> は Type::method 形でも可 — 出力の修飾名をそのまま渡せる)
kenning context <name> [container] [crate:X] [path:S]
                                    定義・直接の呼び元と呼び先・関連テストを一覧表示
                                    (既定は各組 5 件、--limit 0 で全件)
kenning read    <name> [container] [crate:X] [path:S] [--all]
                                    定義本体をそのまま出力 (def + ファイル読みを 1 手に)。
                                    同名は crate:/path:/container で絞る、--all で全部出す
kenning read    <path>:<line>       その行を囲む item の本体 (grep -n → sed を 1 手に)
kenning read    <path>:<from>-<to>  行範囲 (sed -n 'A,Bp' の代わり)。範囲が跨ぐ定義 /
                                    見出しを頭に列挙する
kenning read    <file>#<見出し>      .md の見出し / .toml の [table] / .yml のキー配下
                                    各 read で --max-lines N を指定すると本文を 1 件あたり N 行に制限
                                    (既定 400、0 で無制限)。省略時は続きの行範囲を表示
kenning find    <substr>            symbol 名 + ファイル名 (basename) の部分一致 (発見用。
                                    `find -name '*x*'` 相当も兼ねる)
kenning text    <term>... [-e] [--and] [--files] [path:S]
                                    全テキストファイルの全文検索 + 文脈注釈
                                    (.rs=enclosing symbol / .md=見出し階層 / .toml=[table])。
                                    複数語は既定 OR / --and で全語 AND (grep X | grep Y)、
                                    -e で正規表現、--files で file 別件数だけ (rg -c 相当の
                                    triage)、path: で dir 絞り
kenning callers <name> [container] [crate:X] [path:S] [--audit]  who-calls: 確実 ∪ 未確定候補を位置付きで
                                    (同名は container で、自由関数は `-` か crate: / path: で絞る)
kenning callees <name> [container] [path:S]  呼ぶ先 (outgoing)
kenning edges                       全 cross-file call edge を集計 (from\tto\tcount TSV)
kenning refs    <name> [container]  find-all-references (要 bake; 型参照・読み書きも)
kenning impls   <trait|type>        go-to-implementation (双方向)
kenning impact  <name> [container] [--confirmed-only]
                                    推移的 callers = 変更の影響範囲 (逆 BFS)。既定は値渡し参照
                                    (map(f)) も辿る — 影響範囲は見落としの方が危険なので
kenning tests   <name> [container]  この symbol に届くテスト = impact ∩ is_test ([d] 確定 / [c1] 候補経由)
kenning tests   --since HEAD        変更した Rust 関数・メソッドに届くテスト。本体だけの編集と未追跡ファイルも対象。
                                    [d0] は編集したテスト自身。HEAD の代わりに任意の Git コミットを指定可
kenning path    <from> <to>         A から B への呼び出し経路 1 本 (前方 BFS、同名の委譲は先まで続ける)
kenning across  <name>              index 済み全 repo 横断の精密参照
kenning search  kind:method vis:pub container:Engine path:engine.rs   faceted 等値 AND
kenning search  reachable:0         live root (pub / #[test] / trait 実装 / main / item 直下マクロ) から
                                    到達しない定義 = 消せる候補。鎖・相互再帰の dead な塊も 1 パスで出る
kenning search  attr:<substr>       属性の部分一致 (deprecated / allow(dead_code) / serde / cfg(...))
kenning search  unsafe:block self:ref   unsafe:(1|fn|block|0) = unsafe fn / unsafe block を持つ safe fn (健全性の境界)、
                                    self:(ref|mut|owned|none) = 受け手の種別
kenning search  unsafe:1 reachable-from:Engine::pull_raw   到達性を facet に: reachable-from:X / reaches:X を他の facet と AND
kenning uncovered unsafe:1          どのテストからも静的に届かない fn/method (候補 edge も数えて) = 検証の光が当たっていない unsafe
kenning search  kind:fn callers:0 namecalls:0 test:0   1 段だけの版 (入次数 0)。
                                    callers=確実 / namecalls=名前一致 の被呼び出し数。
                                    method には traitimpl:0 も付ける (trait 実装は trait 経由で呼ばれる)。
                                    定義以外に名前が字句として現れる物は自動除外 (--no-lexical で切れる)
kenning outline <path|dir>          ファイルを読まずに構造把握。dir なら配下 file の地図
                                    (symbol 数 / loc)、`.` で repo の地図
kenning bake                        rust-analyzer を 1 回走らせ SCIP 取込 → RA 級精度
kenning changes --since HEAD        commit していない作業の意味的な差分: 壊れた参照 / シグネチャ変更
                                    (+ 呼び元数) / 新しく dead・繋ぎ忘れ / 呼び元が 0 になった定義。
                                    --since は任意の git ref、sinfo の snap (`snap` / `snap:<id|label>`)、
                                    token。--cursor <name> で動く起点、--json で NDJSON。リファクタ途中の
                                    安い確認で、最後の関門は `cargo check`
kenning stats   [path:<substr>]     index 規模 + 解決の内訳 (path: で repo の一部だけの率)
kenning cache   [ls|prune]          自動 db の棚卸し / 掃除 (repo 消失・旧版、--older-than D、
                                    --dry-run)
kenning --version                   バージョン
```

出力は stdout の決定的な `path:line<TAB>詳細` 行（進捗は stderr）— 各行はそのまま
ファイルリーダに渡せる。repo には短い `CLAUDE.md`（約 2KB）が同梱され、Claude 系エージェントが
プロンプトなしで正しいサブコマンドを選べる — 自分の agent の指示にそのまま写せばいい。全文の
リファレンスは [docs/GUIDE.md](docs/GUIDE.md) で、必要な時だけ読ませる（全文は毎 turn input を食うので
短い方が安い — 下の実 agent の A/B）。

索引対象は rg と同じ規約 — `.gitignore` / `.ignore` と隠しディレクトリを尊重し、`target/` と
`node_modules/` は常に除外。自動の判断が合わない時だけ使う上書き:

| env / flag | 効果 |
|---|---|
| `--db <path>` / `KENNING_DB` | 明示 db を使う (明示 db は自動 index しない) |
| `KENNING_NO_AUTO=1` | 自動 index / update を全部止める |
| `KENNING_NO_STALE=1` | 自動 index は活かしたまま、クエリごとの鮮度チェックだけ止める |
| `KENNING_NO_IGNORE=1` | 索引の作成・更新時に ignore 規則を無効化し、生成された Swift バインディングなども含める |
| `KENNING_BAKE_TIMEOUT=<秒>` | rust-analyzer 1 回の上限 (既定 900)。超えたら `bake` は process group ごと kill して default features に退避し、その選択を repo ごとに記憶する |
| `KENNING_BAKE_DEFAULT_FEATURES=1` | 最初から `features = "all"` を試さない |
| `KENNING_BAKE_RUSTFLAGS=<flags>` | rust-analyzer 実行時に足す `RUSTFLAGS`。Cargo.toml に現れない custom cfg で囲われた repo 用 (`--cfg tokio_unstable` で tokio は 59.2% → 65.0%) |
| `KENNING_RA=<path>` | `bake` に使う rust-analyzer binary |
| `KENNING_AUTO_BAKE=0` | 自動 bake を止める。既定では、一度手で bake した repo は、bake 後に git の commit / sinfo の vup が進んだ時か 20 ファイル変わった時に、裏で焼き直される (`nice`・切り離し、query は待たない)。起動は空いている時だけ (CPU あたり load < 1、空きメモリ、マシンに 1 本、30 分間隔)。`KENNING_NO_AUTO=1` でも止まる |

## 設計の要点

- **誠実な完全性。** `callers` は 3 つのラベル付き集合を返す: *確実*（解決済みエッジの
  逆引き — 誤検出なし）、*候補*（未解決の同名 call-site — 要確認）、*別定義に確定*。
  和集合は grep-complete で、ラベルがどの行を無条件に信じてよいか教える。推測は一切しない。
  parse できない DSL マクロ（`proptest!` 等）の中の呼び出しは `[macro-token]`、
  関数を**値として渡した参照**（`map(f)` / `any(f)`）は `[value-ref]` ラベルの候補として出る —
  呼ぶのは渡した先なので確定はしないが、「使われているか」の問いには答えられる。
- **受け手の型は書いてある物だけ — そして rust-analyzer と突き合わせ済み。** `x.f()` を確定するのは、
  `x` の型をソースから読める時（引数 / `let` の注釈、構造体リテラル、`Self` を返す `T::new()`、
  field の型、戻り値の型、`?`、単一の trait 境界 / `dyn` / `impl Trait`）で、*かつ* Rust の method
  解決が別の所に当たり得ない時だけ（`Vec` のような prelude の型、`&T` への impl、同名 method を持つ
  拡張 trait、`self: Pin<&mut Self>`、re-export された外の型、`#[cfg]` で切り替わる代替、`self` を
  書き換え得る自作マクロ… は確定しない）。それ以外は位置付きの `[method-name]` 候補 — この線を引かないと
  `.next()` / `.len()` が自前の同名 method の「確実な呼び元」として並ぶ。
  `kenning bench infer` は bake 済みの repo を syn 層だけで焼き直し、確定した全 call を同じ位置の
  `.scip` と突き合わせる: **ripgrep・tokio・kenning で誤確定 0**（始めは ripgrep 43 件・tokio 286 件で、
  大半は型推定より前からあった、測ったことのない syn 層の誤りだった）。
- **古い bake は file 単位で落ちる、黙って嘘にはならない。** `bake` は各 file の内容の hash を記録し、
  再 index では bake 後に変わっていない file にだけ SCIP を使う — 行がずれた答えを今のコードに
  結び付けない。自動 bake が次の commit / vup で焼き直す。
- **cfg-blind 回収。** rust-analyzer は活性な cfg 構成しか解析しないので、SCIP は off の
  `#[cfg(...)]` ブランチ内で沈黙する。`syn` は全ブランチを見る。SCIP が沈黙する所は
  保守的な syn resolver にフォールバック — kenning は rust-analyzer 自身が取りこぼす
  impl や caller を見つける。
- **GIGO は明示的。** 精度は食わせた SCIP に等しい。`bake` は `--config-path` で
  `features = "all"` を注入する — RA が見なかった cfg ブランチの call edge は永久に手に入らないから。
  効き目は crate 次第で、それを仮定せず出す: tokio の workspace では今や誤差
  （SCIP 確定 edge は all 8,934 / default 8,853）、逆に enchudb では `features = "all"` が
  上限時間を超えて固まり `bake` は default features に退避する。
  解決率は隠さず表示する。ただし **分母は外部呼び出しを除いた repo 内 call-site**:
  std / 依存 crate への呼び出しは index に定義が無く構造的に解決不能なので、混ぜると
  「率が低い = 精度が低い」に見えてしまう（実際に測れるのは corpus の外部依存率。
  tokio は call-site の 47% が std / dep）。`stats` は内訳（外部 / 同名複数 / 値渡し /
  マクロ）も一緒に出す。
- **index は派生物。** `~/.cache/kenning/` に住み、repo の中には入らず、repo root で
  keying。いつ消してもよい — 次の質問で建て直す。消えた repo (worktree・使い捨て dir) の
  index は、7 日経つと新しい index を作るついでに自動で消える。
- **repo 横断。** SCIP symbol は大域的に一意（crate + version）なので、`across` はある
  repo の定義 symbol を、index 済み全 repo の外部参照テーブルと join する — 単一
  workspace の language server にはできない repo 跨ぎの find-references。

## 実測（再現可能スイート、逸話ではない）

自分で回せる: `./bench/corpus.sh && ./bench/run.sh` — tag 固定の corpus
（tokio @ tokio-1.43.0）、固定乱数 seed、手法は各表の直上に自己記述。全文:
[bench/RESULTS.md](bench/RESULTS.md)（v0.5.1 で取り直し、2026-09-29）。解決の正しさは専用のスイート
`kenning bench infer`（焼き直した直後の repo で）で測る。

**モデルではなく実物の agent** ([bench/AGENT-AB.md](bench/AGENT-AB.md), `./bench/agent-ab.sh`): 下の表の
バイト比は grep 経路のモデル。実際の agent がどれだけ得をするかを見るため、headless の Claude (Opus) に 6 課題を
kenning あり / なしで各 3 回解かせ、kenning と独立に作った正解 (rename + `cargo check`、実際に通ったテストを
記録する目印) で採点した。**正答は差が無い** — grep だけの Opus も、同名 `spawn` 1,140 件から `JoinSet::spawn`
の 25 件を全部当てる。kenning が買ったのは道のり: **費用 1.7〜1.9 分の 1、turn 半分、時間 1.7 分の 1**。差が
一番開くのは「どのテストが届くか」(grep: $0.65 / 122 秒、kenning: $0.23〜0.27 / 約 50 秒)。案内は 1.5KB の
短い物の方が、毎 turn input を食う CLAUDE.md 全文 (15KB) より安かった。

| スイート | tokio (770 files) | ripgrep (207 files) | enchudb (354 files) | 測るもの |
|---|---|---|---|---|
| **agent** — 「誰が X を呼ぶ?」の答えまでのバイト数 | **3.6×** 少・13 呼→1 | **1.4×** 少・3 呼→1 | **14.3×** 少・60 呼→1 | 固定 20 問、grep 経路は*楽観*モデル（下限）vs 実際の `callers` 出力 |
| **beyond** — 「X を変えたら何が壊れる?」(`impact`) | **72×**・1,226 呼→1 | **33×**・12 呼→1 | **74×**・1,372 呼→1 | 推移的 caller BFS: grep 経路 = エージェントが実際にやる手動 grep+read 再帰 |
| **quality** — ランダム 100 symbol の grep ノイズ | 中央値 33% | 中央値 33% | 中央値 29% | `\bname\(` ヒットのうち def/コメント/文字列/別 symbol の割合 = 無駄に読む行 |
| **micro** — warm クエリ遅延 | 166 ns – 4.0 µs | 166 ns – 1.6 µs | 125 ns – 3.7 µs | faceted カウント・def 検索・精密逆引き callers |

同じスイートは他の非サーチクエリも測る: `impls`（go-to-implementation）10.6–23.4×、
`outline`（読まずに構造把握）ソースなら 5–80×（enchudb の 918 KB の `engine.rs` が 80×、tokio の 143 KB CHANGELOG が 30×。ripgrep の
`raw.csv` のようなデータファイルは 1,000× 超だが、それは CSV の話であって本品の手柄ではない）、
`def`（hover: 位置 + シグネチャ + doc 行）6.1–11.6×。faceted クエリは grep 等価物が存在しない — µs で走り、
比ではなく能力として報告する。パターンに注目: **問いが深いほど差が開く** — ripgrep では
素の who-calls は 1.4× だが推移的 impact は 33×、grep 経路は BFS の hop ごとに掛け算になるから。

このばらつきが正直な物語: 優位は symbol がどれだけ広く呼ばれるかに比例する。ripgrep —
小さく、よく分割されていることで有名 — が床（1.4×、中央値の symbol は 3 箇所から呼ばれる）；
enchudb のホットな symbol（60 箇所）は 14.3×。最悪例は grep が最も溺れる所:
enchudb の `tmp` = grep 560 ヒットが、test file ごとに置かれた同名の helper 数十個に散らばる —
kenning はうち 498 件を、実際に届く helper に確定する。

**速さ vs `rg`、100 〜 31,394 files** ([bench/SPEED.md](bench/SPEED.md)、`bench/speed.py`): プロセス起動を含む
コマンド全体の時間。repo ごとに無作為の 30 名 × 15 回、同じ Linux runner で交互に実行（2026-12-23）。`rg` は対象言語の
file だけを読む。

| repo | files | `kenning callers` | `rg` | `kenning impact` | `rg`（深さごとに 1 回） |
|---|---|---|---|---|---|
| ripgrep (Rust) | 100 | **4.0 ms** | 6.1 ms | **6.2–8.4 ms** | 18.3–56 ms |
| tokio (Rust) | 722 | **6.3 ms** | 8.7 ms | **11.6–22 ms** | 33–121 ms |
| rust-analyzer (Rust) | 1,312 | **10.7 ms** | 13.8 ms | **20–27 ms** | 88–289 ms |
| bevy (Rust) | 1,270 | **10.9 ms** | 14.1 ms | **17.9–56 ms** | 22–133 ms |
| rust-lang/rust (Rust) | 31,394 | **89 ms** | 128 ms | **142–169 ms** | 651–3496 ms |
| excalidraw (TS) | 516 | **7.5 ms** | 10.8 ms | **13.4–16.5 ms** | 111–160 ms |
| vscode (TS) | 5,173 | **32 ms** | 38 ms | **78–83 ms** | 73–257 ms |

`callers` は中央値、`impact` は 5 名の範囲。`callers` の差は小さく（1.2〜1.5×）、vscode の遅い方 5% は `rg` より遅い
（56 vs 43 ms）。`impact` は 35 問中 34 問で勝ち（`rg` には辿る名前を全部ただで渡している）。代償は索引で、構築に
ripgrep 0.4 s 〜 rust-lang/rust 30 s、編集直後の最初の 1 問に 38 ms 〜 1.5 s かかる。

**全文検索 vs `rg`**（同じ実行の `text` スイート）: corpus ごとに高頻度語 20 個、同じ語を両
エンジンに投げる。ヒット数は **80 問中 65 問で完全一致**し、差は全て文書化済みの 2 規則に
落ちる — kenning が生成 lock と 1 MiB 超を索引しない分（少なく出る 12 問）と、`rg` が最初の
NUL で打ち切るのに対し kenning は最後まで読む分（ripgrep の `sherlock-nul.txt` で多く出る 3 問）。
wall は同オーダー（4 corpus で rg 6.8–15.2 ms vs text 5.2–22.3 ms）で、その上で kenning の各行には
囲っている関数 / 見出し階層 / TOML table が付く。「Rust repo の中では grep に戻らなくていい」を
支えるのがこのスイート — 追加するまで、ここで唯一実測の無い主張だった。

**vs rust-analyzer** ([bench/VS-RA.md](bench/VS-RA.md), `./bench/vs-ra.sh`):
cold から「who-calls に答えられる」までの時間とメモリ — RA（`analysis-stats`、RA 自身の
ベンチツール）: enchudb で 18.9 s / 3.1 GB、対して kenning syn index: 0.30 s / 118 MB、
以後の常駐ゼロ。精度のトレードと feature スコープの注記は表の隣に明記。

**vs CodeQL** ([bench/VS-CODEQL.md](bench/VS-CODEQL.md), `./bench/vs-codeql.sh`):
GitHub の「code as data」エンジン。その Rust extractor も rust-analyzer ベース — 同じ
アーキテクチャを、ナビゲーションでなくセキュリティ解析向けに作ったもの。enchudb で:
DB 構築 **68 分 / 9.9 GB / 301 MB** vs 2.4 s / 174 MB / 67 MB；who-calls 1 問が
**cache 済でも 47.5 s** vs 0.1 s。lib コードでは回答が完全一致（44 = 44 — 3 本目の独立
相互検証）；CodeQL は現状 `tests/` の caller をほぼ落とす（57 行 vs 117）。QL は kenning が
決してやらない問い（taint tracking）を聞ける — 別の仕事、同じ facts の発想。

**vs Glean (Meta)** ([bench/VS-GLEAN.md](bench/VS-GLEAN.md), `./bench/vs-glean.sh`):
最も純粋な対決 — Glean の Rust 経路も rust-analyzer SCIP なので、**まったく同じ .scip
ファイル**を両エンジンに食わせ、serving 層だけを比べた。取込 8.0 s / 702 MB vs
0.52 s / 268 MB；find-refs 1 問 ~1.0 s vs 0.011 s（Rosetta で説明できるのはせいぜい
2–3×）；回答は一致（57 vs 58、def-role のカウント差 — 4 本目の独立相互検証）。facts の
disk は今は互角（Glean 14 MB vs 14.2 MB、2026-10-05 に今の (より大きい) enchudb で実測。当初の 87 MB はほぼ空の vocab 索引 (#15) と、APFS が実体化する列の前置きの 0 (enchudb#400、enchudb 0.30 で解消)。2026-10-02 に出した 11.7 MB は測り違い）。
Glean は live source に join しないので古い SCIP も優雅に serve できる。

CodeQL / Glean の対決は当時の enchudb スナップショット（175 files）での計測で、リリースごとに
回し直してはいない（68 分の DB 構築を毎回払う意味がない）。主張は桁であって小数第 3 位ではない。

**vs ast-grep**（構造検索; 同じ質問、agent スイート内）: その構造一致は kenning の
確実 ∪ 候補 集合とほぼ一致し、**マクロ引数の分だけ kenning が上回る**（tokio の `registration` 89 → 91+21、
`unbounded_channel` 30 → 66 — 差は `assert!` / `select!` などの引数内呼び出しで、tree-sitter の
3 パターンでは届かない。確実側は SCIP = rust-analyzer 裏付き。ただし **SCIP symbol が
test/example/bench ターゲット間で衝突する場合は確定に使わない**ので、そこは候補に落ちる）—
call-site 検出の独立相互検証。差は: 1 問あたり中央値 58–290 ms（repo walk、
ユーザーが列挙する 3 つの call 形パターン）vs 5–12 ms（index 済み）、そして名前解決が
ない — call が*どの*定義に属すか言えず、impact/path/faceted/cross-repo も無い。

- index 構築（syn 層・SCIP なし、2026-10-05 実測、3 回の中央値）: enchudb 322 files / 5,573 symbols / 65,719 call-sites を
  **0.45 s**、tokio 722 files / 7,723 symbols / 38,428 call-sites を **0.42 s**。
- 1 file 編集後の増分 update: **5–21 ms**（kenning 31 files と enchudb 297 files で 4.8、
  ripgrep 207 files で 12.6、tokio 770 files で 20.8 ms、median）。クエリごとの鮮度チェック
  （dir ゲート付き stat-walk）は 0.8–4.4 ms、`callers` 1 本の全体（プロセス起動込み）は 5–10 ms
  （ベンチ中央値 2026-10-05: kenning 5.3、ripgrep 6.2、tokio 7.8、enchudb 9.6 ms。同じ問いを `rg` で引くと
  8.3–15.2 ms。以後の版はもっと速い → 上の速さの表）。
- `bake`: rust-analyzer のバッチ 1 回、その後 **常駐ゼロ**。実測は ripgrep 7 s / 1.1 GB、
  tokio 28 s / 2.0 GB、enchudb 46 s / 2.3 GB。**repo 内確定率**（分母から std / 依存 crate への
  呼び出しを外した率。後述）の前→後: tokio 33.3% → 70.8%、ripgrep 62.0% → 92.7%
  （ここまで features=all）、enchudb 34.9% → 89.5% — enchudb は features=all が上限時間を
  超えて固まるため *default* features で焼く（上限が存在する理由そのもの）。
  bake 無しでも、syn 層の「書いてある型」の推定と Rust のスコープ規則で（bench infer、v0.6.2）
  **ripgrep 62.0%**（bake 92.7%）、**enchudb 34.9%**（89.5%）、**tokio 33.3%**（70.8%）まで届く —
  どれも誤確定 0（kenning 自身も）。
  tokio が低いのは、ジェネリクス・マクロ生成・cfg の切り替えが多く、推測しない syn 層が黙るべき
  所がまさにそこだから。落とした分は位置付きの候補として残る。

## 設計の取引 — やらないこと、とその代償

上の数字は全部「何かをやらない」ことで買っている。台帳:

| やらないこと | 買ったもの | 代償（実測・実感） |
|---|---|---|
| 本格的な型推論（trait 解決・ジェネリクスの推論・std の戻り値の型）— 使うのは*書いてある*型だけ | 0.3 s 構築、5–21 ms 増分、cfg 全ブランチ被覆 | syn のみの解決は書き方次第で 22–81%（tokio 22%、ripgrep 56%）；RA 級は `bake`（7–46 s / 1.1–2.3 GB の RA 1 回、自動で焼き直し）が要る |
| hover / 補完 / 診断 | 常駐ゼロ、LSP プロトコル不要 | 人間のエディタにはならない；型はエージェントが `cargo check` で得る |
| マクロ展開 | per-file の parse 速度 | **展開後に**生まれる call / impl は見えない (`println!("{}", f())` / `criterion_group!(g, f)` のように引数として書かれた呼び出し・参照は関数の中でも item 直下でも拾う) |
| 常駐サーバ / file watcher | RAM 0、運用ゼロ、SSH 先で動く | 毎クエリ 0.8–4.4 ms の stat-walk（CLI 往復まで含めて 5–12 ms）；warm-µs の数字は in-process のみ |
| SCIP の as-is serve（代わりに live source へ位置 join） | 答えが常に今のコードを指す | bake 後に変わった file は syn 層に落ちる（file 単位の内容 hash）；自動 bake が次の commit / vup で焼き直す |
| 推測（解決の偽装をしない） | 確実集合に誤検出ゼロ | エージェントは*候補*バケットの目視が残る |
| 汎用クエリ言語（Angle/QL） | 学習コストゼロ、µs の答え | 任意の関係クエリ（taint tracking）は CodeQL の領分のまま |
| Rust 以外の言語（今は） | 深さ（cfg 回収、trait コンテナ） | TS/Python repo では無力；fact schema 自体は言語中立 |
| disk 節約 | 全列自動 index + syn グラフを SCIP と並走 | 14.2 MB vs Glean の 14 MB (#15 / enchudb#400 の前は 87 MB) |

**~15 コマンドで足りるのか？** 閉じた集合ではない — エージェントが実際に聞く質問の語彙
（定義 / 利用者 / 呼ぶ先 / 影響範囲 / 実装 / 経路 / 構造）を dogfooding で育てたもの。実運用で
逃げ道（grep + ファイル読み）が要ったのは長い尾に対してで、ナビゲーションではない。欠けが
出たら新コマンドは午後の仕事であってプロジェクトではない: facts は既に store にある —
`tests <name>`（どのテストがこの symbol を通るか）は文字通り `impact ∩ is_test` で、既存の
facts の合成として一度の作業で足せた。資産はコマンド一覧ではなく schema。

## ライセンス

MIT。ストレージエンジン ([enchudb](https://github.com/Mutafika/enchudb)) は別ライセンス
（FSL-1.1-Apache-2.0）。
