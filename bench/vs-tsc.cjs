// TypeScript の答え合わせ: kenning が「確定」と言った呼び出しを、TypeScript コンパイラの解決先と突き合わせる。
// 使い方: node bench/vs-tsc.cjs <typescript の dir> <corpus の root> <tsconfig>   (結果は markdown で stdout)
//   定義は「file:行#class#名前」で比べる (名前だけだと、同じ file の別 class の同名 method を取り違えても気づかない)。
//   呼び出しは行までしか分からないので、行ごとに本数を比べる。同じ行に行き先の違う同名の呼び出しがあって
//   どちらを指したか決められない物は、正解に数えず ambiguous に出す。
//   この判定そのものの試験は bench/vs-tsc-test.cjs。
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

/** コンパイラ側の正解: `file:line` → その行の呼び出しの解決先 (`file:line#class#name`)。 */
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
  const lineOf = n => { const f = n.getSourceFile(); return f.getLineAndCharacterOfPosition(n.getStart(f)).line + 1; };
  // kenning の定義の行は宣言文の頭 (`export` や `const` のある行。member の decorator は含まない)、class は一番内側の宣言
  const defKey = d => {
    let owner = d.parent;
    while (owner && !(ts.isClassDeclaration(owner) || ts.isInterfaceDeclaration(owner))) owner = owner.parent;
    const start = ts.isVariableDeclaration(d) && ts.isVariableStatement(d.parent.parent) ? d.parent.parent
      : ts.isClassElement(d) && d.modifiers ? d.modifiers.find(m => !ts.isDecorator(m)) || d.name || d : d;
    const name = d.name ? d.name.getText().replace(/^['"`]|['"`]$/g, '') : 'default';
    return `${d.getSourceFile().fileName}:${lineOf(start)}#${owner?.name?.text ?? '-'}#${name}`;
  };
  // `export default memo(Foo)` の実体は Foo
  const declarationsOf = s => {
    if (s && s.flags & ts.SymbolFlags.Alias) s = checker.getAliasedSymbol(s);
    return (s?.declarations || []).flatMap(d => {
      if (!ts.isExportAssignment(d)) return d.name || ts.isFunctionDeclaration(d) || ts.isClassDeclaration(d) ? [d] : [];
      let e = d.expression;
      while (ts.isCallExpression(e) && /^(React\.)?(memo|forwardRef)$/.test(e.expression.getText()) && e.arguments.length) e = e.arguments[0];
      const inner = ts.isIdentifier(e) && checker.getSymbolAtLocation(e);
      return inner ? declarationsOf(inner) : [];
    });
  };
  for (const sf of prog.getSourceFiles()) {
    if (sf.fileName.includes('/node_modules/') || !sf.fileName.startsWith(prefix)) continue;
    files.add(sf.fileName);
    (function visit(n) {
      const name = callee(n);
      if (name) {
        const decls = declarationsOf(checker.getSymbolAtLocation(name));
        const key = `${sf.fileName}:${lineOf(name)}`;
        if (!truth.has(key)) truth.set(key, []);
        truth.get(key).push({
          name: name.text,
          defs: decls.map(defKey),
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
  let confirmed = 0, ambiguous = 0;
  const queue = [...syms.values()];
  await Promise.all(Array.from({ length: os.cpus().length }, async () => {
    for (let s; (s = queue.pop());) {
      let mode = '', defs = [];
      const rows = new Map(); // `呼び出し行>定義` → 確定と言った本数
      for (const l of (await ask(['callers', s.name, s.container, `path:${s.file}`])).split('\n')) {
        const head = l.match(/^(\/.*?:\d+)\t/);
        // 同じ class に同名が複数 (overload・関数の中の同名) あれば、定義ごとに節が分かれる
        if (head) { defs = mode === 'def' ? [...defs, head[1]] : [head[1]]; mode = 'def'; continue; }
        if (l.includes('confirmed callers')) mode = 'confirmed';
        else if (l.includes('unresolved candidates')) mode = 'candidate';
        else if (l.includes('resolved to another')) mode = 'elsewhere';
        const m = l.match(/^    (\/.*?):(\d+)\t(.*)/);
        if (!m || !files.has(m[1]) || mode === 'elsewhere') continue;
        const at = `${m[1]}:${m[2]}`;
        for (const d of defs) {
          const key = `${at}>${d}#${s.container}#${s.name}`;
          if (mode === 'confirmed') rows.set(key, { n: (rows.get(key)?.n || 0) + 1, text: m[3] });
          else if (!found.has(key)) found.set(key, 'candidate');
        }
      }
      for (const [key, { n, text }] of rows) {
        const [at, def] = key.split('>');
        confirmed += n;
        found.set(key, 'confirmed');
        const calls = truth.get(at) || [], right = calls.filter(c => c.defs.includes(def));
        for (let i = right.length; i < n; i++)
          wrong.push(`${at} -> ${def} | ${text.slice(0, 110)} | compiler: ${calls.map(c => `${c.name} => ${c.defs.join(' & ') || '(no target)'}`).join('; ') || '(no call on this line)'}`);
        // 同名で行き先の違う呼び出しが同じ行にあり= どれを指したか決められない
        const others = calls.filter(c => !c.defs.includes(def) && right.some(r => r.name === c.name));
        if (others.length) ambiguous += Math.min(n, right.length);
      }
    }
  }));

  const reach = { confirmed: 0, candidate: 0, missed: 0 };
  for (const [at, calls] of truth) for (const c of calls) {
    if (!c.counted || !c.defs.some(d => d.startsWith(prefix) && !d.includes('/node_modules/'))) continue;
    const modes = c.defs.map(d => found.get(`${at}>${d}`));
    reach[modes.includes('confirmed') ? 'confirmed' : modes.includes('candidate') ? 'candidate' : 'missed']++;
  }
  const total = reach.confirmed + reach.candidate + reach.missed, pct = n => `${n} (${(100 * n / total).toFixed(1)}%)`;
  console.log(`| ${path.basename(root)} | ${files.size} | ${confirmed} | **${wrong.length}** | ${ambiguous} | ${total} | ${pct(reach.confirmed)} | ${pct(reach.candidate)} | ${pct(reach.missed)} |`);
  if (wrong.length) console.error(`${path.basename(root)}: ${wrong.length} disagreements\n` + wrong.slice(0, SHOWN).join('\n').replaceAll(prefix, ''));
  fs.rmSync(tmp, { recursive: true });
})().catch(e => { console.error(e); process.exit(1); });
