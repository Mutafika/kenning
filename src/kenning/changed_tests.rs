//! `tests --since <git ref>` はシグネチャが変わらない編集も対象にする。
//! Git の作業ツリー側の行番号だけを現在の index と突き合わせる。過去の index は不要。

use super::*;

fn git_output(root: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new("git").arg("-C").arg(root).args(args).output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

#[derive(Default)]
struct FileDiff {
    path: String,
    // 新側の (開始行, 行数)。削除のみなら (直前の行, 0)。
    hunks: Vec<(usize, usize)>,
}

fn rust_diff(root: &str, gitref: &str) -> Result<Vec<FileDiff>, String> {
    let rev = git_output(root, &["rev-parse", "--verify", "--end-of-options", &format!("{gitref}^{{commit}}")])
        .map_err(|e| format!("invalid git ref {gitref:?} in {root}: {e}"))?;
    let commit = std::str::from_utf8(&rev).map_err(|e| e.to_string())?.trim();
    // --raw -z のファイル名を patch 順で使う。+++ の引用符・空白・非 ASCII の解釈を避ける。
    let diff = git_output(root, &["diff", "--raw", "-z", "--patch", "-U0", "--inter-hunk-context=0",
        "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames", "--relative", commit, "--", "*.rs"])?;
    let mut files = Vec::new();
    if !diff.is_empty() {
        let bad = "unexpected git diff format";
        let mut fields = diff.split(|&b| b == 0);
        loop {
            let meta = fields.next().ok_or(bad)?;
            if meta.is_empty() { break; }
            if !meta.starts_with(b":") { return Err(bad.into()); }
            let path = fields.next().ok_or(bad)?;
            files.push(FileDiff { path: String::from_utf8_lossy(path).into_owned(), ..Default::default() });
        }
        let patch = fields.next().ok_or(bad)?;
        let mut patches = files.iter_mut();
        let mut current = None;
        for line in String::from_utf8_lossy(patch).lines() {
            if line.starts_with("diff --git ") {
                current = Some(patches.next().ok_or(bad)?);
            } else if let Some(header) = line.strip_prefix("@@ -") {
                let range = header.split_whitespace().nth(1).and_then(|r| r.strip_prefix('+')).ok_or(bad)?;
                let (start, count) = range.split_once(',').unwrap_or((range, "1"));
                let number = |n: &str| n.parse::<usize>().map_err(|_| bad);
                current.as_mut().ok_or(bad)?.hunks.push((number(start)?, number(count)?));
            }
        }
        if patches.next().is_some() { return Err(bad.into()); }
    }
    // git diff に出ない未追跡ファイルは全行が新しい。
    let new = git_output(root, &["ls-files", "--others", "--exclude-standard", "-z", "--", "*.rs"])?;
    for path in new.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        files.push(FileDiff { path: String::from_utf8_lossy(path).into_owned(), hunks: vec![(1, usize::MAX)] });
    }
    Ok(files)
}

pub(crate) fn changed_functions(db: &Database, gitref: &str) -> Result<Vec<EntityId>, String> {
    let (root, _) = read_meta(db).filter(|(r, _)| !r.is_empty()).ok_or("index has no source root")?;
    let files = rust_diff(&root, gitref)?;
    let file_t = db.get_table("file").unwrap();
    let sym_t = db.get_table("sym").unwrap();
    let mut defs = Vec::new();
    let mut skipped = Vec::new();
    for file in &files {
        let path = Path::new(&root).join(&file.path);
        let fe = file_t.where_eq("path", path.to_string_lossy().as_ref()).find().unwrap().into_iter().next();
        let Some(fe) = fe.filter(|_| !file.hunks.is_empty()) else {
            skipped.push(file.path.as_str());
            continue;
        };
        let src = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if hash_u32(&src) != num(file_t.entity(fe).get("hash")) {
            return Err(format!("stale index for {} — run `kenning update`", path.display()));
        }
        let lines: Vec<_> = src.lines().collect();
        let mut mapped = vec![false; file.hunks.len()];
        for e in sym_t.all().where_ref("file", fe).find().unwrap() {
            let sym = sym_t.entity(e);
            if !matches!(num(sym.get("kind")), K_FN | K_METHOD) { continue; }
            let start = extend_up(&lines, num(sym.get("line")) as usize);
            let end = num(sym.get("end_line")) as usize;
            let mut hit = false;
            for (i, &(line, count)) in file.hunks.iter().enumerate() {
                // 削除だけなら残った定義の内部にある隙間だけを拾う。隣の関数には帰属させない。
                let overlaps = if count == 0 { start <= line && line < end } else { line <= end && line.saturating_add(count) > start };
                if overlaps {
                    mapped[i] = true;
                    hit = true;
                }
            }
            if hit { defs.push(e); }
        }
        if mapped.contains(&false) { skipped.push(file.path.as_str()); }
    }
    println!("# since {gitref}: {} changed Rust files, {} changed functions/methods", files.len(), defs.len());
    if !skipped.is_empty() {
        println!("# changes outside indexed functions (including deletions) in {} files, e.g. {} — selection may be incomplete", skipped.len(), skipped[0]);
    }
    Ok(defs)
}
