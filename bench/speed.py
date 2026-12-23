#!/usr/bin/env python3
"""kenning と rg の速さを、規模の違う repo で測る。結果は markdown (stdout) と生データ (--json)。

使い方: python3 bench/speed.py <名前>=<repo の dir>:<rust|ts> ... [--json out.json] [--base <比べる古い kenning>]
公平さのために:
  - 名前は固定 seed で選んだ 30 個。呼び出しの多い名前だけを選ばない
  - rg には言語の絞り込みを付ける (対象の言語の file だけを読む = rg に一番有利な形)
  - 同じ名前を kenning / rg の順に交互に走らせ、機械の揺れを両方に乗せる。出力は捨てる
  - 「何が壊れる?」の rg 側は、読む時間と考える時間を数えず、辿る名前も kenning の答えから貰う (= 下限)
"""
import json, os, random, re, shutil, statistics as st, subprocess, sys, time

SEED, N_NAMES, REPS, WARMUP = 42, 30, 15, 2
IMPACT_QUESTIONS, IMPACT_MAX_SYMS, IMPACT_REPS = 5, 300, 3
COLD_REPS, INDEX_REPS, EDIT_REPS = 5, 3, 10
MAC = sys.platform == "darwin"
DEVNULL = os.open(os.devnull, os.O_WRONLY)
ENV = dict(os.environ, KENNING_AUTO_BAKE="0")
EXT = {"rust": ".rs", "ts": ".ts"}


def run(argv, env=ENV):
    """1 回走らせて (wall ms, cpu ms, peak MB)。子は posix_spawn で直に起こす (shell を挟まない)。"""
    acts = [(os.POSIX_SPAWN_DUP2, DEVNULL, 1), (os.POSIX_SPAWN_DUP2, DEVNULL, 2)]
    t = time.perf_counter()
    pid = os.posix_spawn(argv[0], argv, env, file_actions=acts)
    _, status, ru = os.wait4(pid, 0)
    wall = (time.perf_counter() - t) * 1e3
    # rg の 1 は「該当なし」
    if os.waitstatus_to_exitcode(status) not in (0, 1):
        raise SystemExit(f"failed: {argv}")
    return wall, (ru.ru_utime + ru.ru_stime) * 1e3, ru.ru_maxrss / (1048576 if MAC else 1024)


def out(*argv, env=ENV):
    return subprocess.run(argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True).stdout


def med(xs):
    return st.median(xs)


def p95(xs):
    return sorted(xs)[min(len(xs) - 1, int(len(xs) * 0.95))]


def drop_caches():
    subprocess.run(["sudo", "purge"] if MAC else ["sudo", "sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"], check=True)


def rg_calls(names, lang):
    alt = names[0] if len(names) == 1 else "(?:" + "|".join(names) + ")"
    return [RG, "-n", "-t", lang, rf"\b{alt}\s*\(", "."]


def impact_levels(name):
    """impact の答えを深さごとの名前に分ける (確定した呼び出し元だけ)。"""
    levels = []
    for line in out(K, "impact", name, "--limit", "0").splitlines():
        if re.match(r"  depth \d+ ", line):
            levels.append([])
        elif line.startswith("  ") and not line.startswith("    "):
            break  # 候補経由の節
        elif levels and (m := re.match(r"    \S+:\d+\t.*?\b(?:fn|method) (\S+)", line)):
            levels[-1].append(re.escape(m[1].rsplit("::", 1)[-1]))
    return levels


def measure(name, root, lang):
    os.chdir(root)
    r = {"name": name, "lang": lang}
    files = [f for f in out("git", "ls-files").splitlines() if f.endswith((".rs",) if lang == "rust" else (".ts", ".tsx", ".mts", ".cts"))]
    r["files"] = len(files)
    r["mb"] = sum(os.path.getsize(f) for f in files if os.path.isfile(f)) / 1e6

    db = os.path.join(os.environ.get("RUNNER_TEMP", "/tmp"), f"speed-{name}.db")
    idx = []
    for _ in range(INDEX_REPS):
        shutil.rmtree(db, ignore_errors=True)
        idx.append(run([K, "index", ".", "--db", db]))
    r["index_ms"], r["index_mb"] = med([x[0] for x in idx]), max(x[2] for x in idx)
    r["db_mb"] = sum(os.stat(os.path.join(d, f)).st_blocks * 512 for d, _, fs in os.walk(db) for f in fs) / 1e6
    shutil.rmtree(db, ignore_errors=True)
    out(K, "callers", "main")  # 普段の置き場にも作っておく

    defs = set()
    for kind in ("fn", "method"):
        for line in out(K, "search", f"kind:{kind}", f"lang:{lang}", "--limit", "0").splitlines():
            if m := re.match(r"\S+:\d+\t.*?\b(?:fn|method) (\S+)", line):
                n = m[1].rsplit("::", 1)[-1]
                if re.fullmatch(r"[A-Za-z_]\w{2,}", n):
                    defs.add(n)
    names = random.Random(SEED).sample(sorted(defs), N_NAMES)
    r["names"] = names

    # 1. 「誰が呼ぶ?」を交互に
    cmds = {"kenning": lambda n: [K, "callers", n], "rg": lambda n: rg_calls([n], lang)}
    envs = dict.fromkeys(cmds, ENV)
    if BASE:  # 版ごとに索引の形式が違うので db を分ける
        base_db = os.path.join(os.environ.get("RUNNER_TEMP", "/tmp"), f"base-{name}.db")
        r["base"] = {"index_ms": med([run([BASE, "index", ".", "--db", base_db])[0] for _ in range(INDEX_REPS)])}
        cmds["base"], envs["base"] = (lambda n: [BASE, "callers", n]), dict(ENV, KENNING_DB=base_db)
    q = {k: [] for k in cmds}
    for rep in range(-WARMUP, REPS):
        for n in names:
            for k, argv in cmds.items():
                x = run(argv(n), envs[k])
                if rep >= 0:
                    q[k].append(x)
    r["callers"] = {k: {"med": med([x[0] for x in v]), "p95": p95([x[0] for x in v]), "cpu": med([x[1] for x in v]), "rss": max(x[2] for x in v)} for k, v in q.items()}

    cmds.pop("base", None)
    base_env = envs.get("base")

    if BASE:  # 速くなっても答えが変わっていたら意味が無い
        asks = [(c, n, "--limit", "0") for n in names for c in ("def", "callers", "impact", "tests", "context")]
        r["base"]["asked"] = len(asks)
        r["base"]["differ"] = [" ".join(a[:2]) for a in asks if out(K, *a) != out(BASE, *a, env=base_env)]

    # 2. 内訳: 起動だけ / 変更確認なし / 普段
    nostale = dict(ENV, KENNING_NO_STALE="1")
    parts = {"spawn": [], "start": [], "nostale": [], "full": []}
    for _ in range(REPS):
        for n in names[:10]:
            parts["spawn"].append(run([TRUE])[0])
            parts["start"].append(run([K, "--version"])[0])
            parts["nostale"].append(run([K, "callers", n], nostale)[0])
            parts["full"].append(run([K, "callers", n])[0])
    r["parts"] = {k: med(v) for k, v in parts.items()}

    # 3. OS の file cache なし
    cold = {k: [] for k in cmds}
    for n in names[:COLD_REPS]:
        for k, argv in cmds.items():
            drop_caches()
            cold[k].append(run(argv(n))[0])
    r["cold"] = {k: med(v) for k, v in cold.items()}

    # 4. 1 file 編集した直後の 1 問
    editable = sorted(f for f in files if os.path.isfile(f) and f.endswith(EXT[lang]))
    target = os.path.join(root, editable[len(editable) // 2])
    original, edits, base_edits = open(target, "rb").read(), [], []
    try:
        for i in range(EDIT_REPS):
            with open(target, "wb") as f:
                f.write(original + f"\n// speed.py {i}\n".encode())
            edits.append(run([K, "callers", names[i]])[0])
            if BASE:
                base_edits.append(run([BASE, "callers", names[i]], base_env)[0])
    finally:
        with open(target, "wb") as f:
            f.write(original)
    out(K, "callers", names[0])
    r["edit_ms"] = med(edits)
    if BASE:
        run([BASE, "callers", names[0]], base_env)
        r["base"]["edit_ms"] = med(base_edits)

    # 5. 「何が壊れる?」: 影響の広い順に 5 問 (広すぎる物は rg 側が終わらないので除く)
    qs = sorted(((sum(map(len, lv)), n, lv) for n in names if (lv := impact_levels(n))), reverse=True)
    r["impact"] = []
    for size, n, levels in [x for x in qs if x[0] <= IMPACT_MAX_SYMS][:IMPACT_QUESTIONS]:
        seen, rounds = {re.escape(n)}, [[re.escape(n)]]
        for lv in levels:
            fresh = sorted(set(lv) - seen)
            seen.update(fresh)
            if fresh:
                rounds.append(fresh)
        ks, bs = [], []
        for _ in range(REPS if BASE else IMPACT_REPS):
            ks.append(run([K, "impact", n])[0])
            if BASE:
                bs.append(run([BASE, "impact", n], base_env)[0])
        k = med(ks)
        one = med([sum(run(rg_calls([m], lang))[0] for lv in rounds for m in lv) for _ in range(IMPACT_REPS)])
        batched = med([sum(run(rg_calls(lv, lang))[0] for lv in rounds) for _ in range(IMPACT_REPS)])
        r["impact"].append({"name": n, "syms": size, "kenning": k, "rg": one, "rg_calls": len(seen), "batched": batched, "rounds": len(rounds), "base": med(bs) if bs else None})
    return r


def report(rs):
    f = lambda x: f"{x:.0f}" if x >= 100 else f"{x:.1f}"
    p = print
    p("# Speed: kenning vs ripgrep\n")
    p(f"Generated by `bench/speed.py` with {out(K, '--version').strip()} and {out(RG, '--version').splitlines()[0]} on {os.environ.get('KENNING_BENCH_HOST', sys.platform)}, {os.cpu_count()} CPUs.")
    p("No bake (syntax only). Wall-clock time includes process start. ripgrep reads only files of the language.\n")
    p(f"## Who calls X?\n\n{N_NAMES} random function and method names × {REPS} runs each, kenning and ripgrep alternating, files cached.\n")
    p("| repo | files | source | kenning median | p95 | rg median | p95 | rg / kenning | kenning CPU | rg CPU |\n|---|---|---|---|---|---|---|---|---|---|")
    for r in rs:
        k, g = r["callers"]["kenning"], r["callers"]["rg"]
        p(f"| {r['name']} ({r['lang']}) | {r['files']:,} | {r['mb']:.0f} MB | {f(k['med'])} ms | {f(k['p95'])} ms | {f(g['med'])} ms | {f(g['p95'])} ms | **{g['med'] / k['med']:.1f}×** | {f(k['cpu'])} ms | {f(g['cpu'])} ms |")
    if BASE:
        pair = lambda b, k: f"{f(b)} → {f(k)} ms (**{b / k:.2f}×**)"
        p(f"\n### Against {out(BASE, '--version').strip()} (same machine, same run)\n\nBefore → now. Above 1× = faster now. `impact` is the sum of the questions below.\n")
        p("| repo | callers | impact | first query after an edit | full build |\n|---|---|---|---|---|")
        for r in rs:
            b, i = r["base"], r["impact"]
            p(f"| {r['name']} | {pair(r['callers']['base']['med'], r['callers']['kenning']['med'])} | {pair(sum(x['base'] for x in i), sum(x['kenning'] for x in i)) if i else '-'} | {pair(b['edit_ms'], r['edit_ms'])} | {pair(b['index_ms'], r['index_ms'])} |")
        p("\nSame answers (`def`, `callers`, `impact`, `tests`, `context`): " + ", ".join(
            f"{r['name']} {r['base']['asked'] - len(r['base']['differ'])}/{r['base']['asked']}" + (f" (differ: {', '.join(r['base']['differ'][:5])})" if r["base"]["differ"] else "") for r in rs))
    p(f"\n## What breaks if X changes?\n\nUp to {IMPACT_QUESTIONS} of the same names, widest impact first (at most {IMPACT_MAX_SYMS} symbols). ripgrep gets the names to follow for free, and reading or thinking")
    p("time is not counted. *one by one* = one search per name. *batched* = one search per depth, with all names in one pattern.\n")
    p("| repo | name | affected | kenning, 1 command | rg one by one | rg batched |\n|---|---|---|---|---|---|")
    for r in rs:
        for i in r["impact"]:
            p(f"| {r['name']} | `{i['name']}` | {i['syms']} | {f(i['kenning'])} ms | {f(i['rg'])} ms ({i['rg_calls']} commands) | {f(i['batched'])} ms ({i['rounds']} commands) |")
    p("\n## What the index costs\n")
    p("| repo | full build | peak memory | index size | first query after editing one file | cold cache: kenning | cold cache: rg |\n|---|---|---|---|---|---|---|")
    for r in rs:
        p(f"| {r['name']} | {r['index_ms'] / 1e3:.2f} s | {r['index_mb']:.0f} MB | {r['db_mb']:.1f} MB | {f(r['edit_ms'])} ms | {f(r['cold']['kenning'])} ms | {f(r['cold']['rg'])} ms |")
    p("\n## Where a query's time goes\n\nMedians of whole runs, so each step includes the ones before it.\n")
    p("| repo | start a process | start kenning | + answer | + check files for changes |\n|---|---|---|---|---|")
    for r in rs:
        x = r["parts"]
        p(f"| {r['name']} | {f(x['spawn'])} ms | {f(x['start'])} ms | {f(x['nostale'])} ms | {f(x['full'])} ms |")


if __name__ == "__main__":
    args = sys.argv[1:]
    def option(flag):
        if flag not in args:
            return None
        i = args.index(flag)
        args.pop(i)
        return os.path.abspath(args.pop(i))

    js, BASE = option("--json"), option("--base")
    K, RG, TRUE = (shutil.which(c) or sys.exit(f"{c} not found") for c in ("kenning", "rg", "true"))
    rs = []
    for a in args:
        name, rest = a.split("=", 1)
        root, lang = rest.rsplit(":", 1)
        t = time.time()
        rs.append(measure(name, os.path.realpath(os.path.expanduser(root)), lang))
        print(f"# {name}: {time.time() - t:.0f}s", file=sys.stderr)
        if js:
            json.dump(rs, open(js, "w"), indent=1)
    report(rs)
