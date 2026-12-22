// TypeScript の答え合わせ: kenning が「確定」と言った呼び出しを、TypeScript コンパイラの解決先と突き合わせる。
// 使い方: node bench/vs-tsc.cjs <typescript の dir> <corpus の root> <tsconfig>   (結果は markdown で stdout)
//   corpus 側の依存 (node_modules) を先に入れておくこと。無いとコンパイラ側が型を読めず、正解が作れない。
const cp = require('child_process'), fs = require('fs'), os = require('os'), path = require('path');
const { promisify } = require('util');
const execFile = promisify(cp.execFile);

const [tsDir, rootArg, cfgArg] = process.argv.slice(2);
if (!cfgArg) { console.error('usage: vs-tsc.cjs <typescript dir> <corpus root> <tsconfig>'); process.exit(2); }
const ts = require(path.resolve(tsDir));
const root = fs.realpathSync(rootArg), prefix = root + path.sep;
const KENNING = process.env.KENNING || 'kenning';
const MAX_BUFFER = 1e8, SHOWN = 40;

/** コンパイラ側の正解: `file:line` → その行の呼び出しの解決先 (`file#name`)。 */
function compilerTruth() {
  const cfg = ts.getParsedCommandLineOfConfigFile(path.resolve(root, cfgArg), { noEmit: true },
    { ...ts.sys, onUnRecoverableConfigFileDiagnostic: d => { throw new Error(ts.flattenDiagnosticMessageText(d.messageText, '\n')); } });
  const prog = ts.createProgram(cfg.fileNames, cfg.options), checker = prog.getTypeChecker();
  const truth = new Map(), files = new Set();
  const callee = n => {
    let e = ts.isCallExpression(n) || ts.isNewExpression(n) ? n.expression
      : ts.isTaggedTemplateExpression(n) ? n.tag
      : ts.isJsxOpeningElement(n) || ts.isJsxSelfClosingElement(n) ? n.tagName : null;
    while (e && (ts.isParenthesizedExpression(e) || ts.isNonNullExpression(e))) e = e.expression;
    if (e && ts.isPropertyAccessExpression(e)) e = e.name;
    return e && (ts.isIdentifier(e) || ts.isPrivateIdentifier(e)) ? e : null;
  };
  const nested = d => { for (let p = d.parent; p; p = p.parent) if (ts.isFunctionLike(p)) return true; return false; };
  for (const sf of prog.getSourceFiles()) {
    if (sf.fileName.includes('/node_modules/') || !sf.fileName.startsWith(prefix)) continue;
    files.add(sf.fileName);
    (function visit(n) {
      const name = callee(n);
      if (name) {
        let s = checker.getSymbolAtLocation(name);
        if (s && s.flags & ts.SymbolFlags.Alias) s = checker.getAliasedSymbol(s);
        const decls = (s?.declarations || []).filter(d => d.name || ts.isFunctionDeclaration(d) || ts.isExportAssignment(d));
        const key = `${sf.fileName}:${sf.getLineAndCharacterOfPosition(name.getStart(sf)).line + 1}`;
        if (!truth.has(key)) truth.set(key, []);
        truth.get(key).push({
          name: name.text,
          defs: decls.map(d => `${d.getSourceFile().fileName}#${d.name ? d.name.getText() : 'default'}`),
          // 比べる対象は、repo 内で関数の外に定義された関数・method・class・変数
          counted: decls.some(d => !nested(d)) && /Function|Method|Class|VariableDecl/.test(ts.SyntaxKind[decls[0].kind]),
        });
      }
      ts.forEachChild(n, visit);
    })(sf);
  }
  return { truth, files };
}

(async () => {
  const { truth, files } = compilerTruth();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vs-tsc-')), db = path.join(tmp, 'k.db');
  const env = { ...process.env, KENNING_NO_AUTO: '1', KENNING_NO_STALE: '1' };
  const run = async a => (await execFile(KENNING, a, { env, cwd: root, maxBuffer: MAX_BUFFER })).stdout;
  await run(['index', root, '--db', db]);
  const ask = a => run([...a, '--db', db, '--limit', '0']);

  const syms = new Map();
  for (const l of (await ask(['search', 'lang:ts'])).split('\n')) {
    const m = l.match(/^(\/.*?):\d+\t.*?\b(?:fn|method|class|const|property) (\S+?)  \(/);
    if (!m || !files.has(m[1])) continue;
    const i = m[2].lastIndexOf('::');
    const s = { file: m[1], name: i < 0 ? m[2] : m[2].slice(i + 2), container: i < 0 ? '-' : m[2].slice(0, i) };
    syms.set(`${s.file}#${s.container}#${s.name}`, s);
  }
  if (!syms.size) throw new Error('kenning returned no TypeScript symbols');

  const found = new Map(), wrong = [];
  let confirmed = 0;
  const queue = [...syms.values()];
  await Promise.all(Array.from({ length: os.cpus().length }, async () => {
    for (let s; (s = queue.pop());) {
      const def = `${s.file}#${s.name}`;
      let mode = '';
      for (const l of (await ask(['callers', s.name, s.container, `path:${s.file}`])).split('\n')) {
        if (l.includes('confirmed callers')) mode = 'confirmed';
        else if (l.includes('unresolved candidates')) mode = 'candidate';
        const m = l.match(/^    (\/.*?):(\d+)\t(.*)/);
        if (!m || !files.has(m[1])) continue;
        const at = `${m[1]}:${m[2]}`, key = `${at}>${def}`;
        if (mode !== 'confirmed') { if (!found.has(key)) found.set(key, mode); continue; }
        confirmed++;
        found.set(key, mode);
        const t = truth.get(at) || [];
        if (!t.some(x => x.defs.includes(def) || x.defs.includes(`${s.file}#default`)))
          wrong.push(`${at} -> ${def} | ${m[3].slice(0, 110)} | compiler: ${t.map(x => `${x.name} => ${x.defs.join(' & ') || '(no target)'}`).join('; ') || '(no call on this line)'}`);
      }
    }
  }));

  const reach = { confirmed: 0, candidate: 0, missed: 0 };
  for (const [at, calls] of truth) for (const c of calls) {
    const def = c.counted && c.defs.find(d => d.startsWith(prefix) && !d.includes('/node_modules/'));
    if (def) reach[found.get(`${at}>${def}`) || 'missed']++;
  }
  const total = reach.confirmed + reach.candidate + reach.missed, pct = n => `${n} (${(100 * n / total).toFixed(1)}%)`;
  console.log(`| ${path.basename(root)} | ${files.size} | ${confirmed} | **${wrong.length}** | ${total} | ${pct(reach.confirmed)} | ${pct(reach.candidate)} | ${pct(reach.missed)} |`);
  if (wrong.length) console.error(`${path.basename(root)}: ${wrong.length} disagreements\n` + wrong.slice(0, SHOWN).join('\n').replaceAll(prefix, ''));
  fs.rmSync(tmp, { recursive: true });
})().catch(e => { console.error(e); process.exit(1); });
