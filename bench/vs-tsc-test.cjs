// vs-tsc.cjs の判定の試験: わざと間違えた kenning の答えを渡し、見逃さないことを確かめる。
// 使い方: node bench/vs-tsc-test.cjs <typescript の dir>
const cp = require('child_process'), fs = require('fs'), os = require('os'), path = require('path');
const [tsDir] = process.argv.slice(2);
if (!tsDir) { console.error('usage: vs-tsc-test.cjs <typescript dir>'); process.exit(2); }
const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'vs-tsc-test-')));
const file = path.join(root, 'm.ts');
fs.writeFileSync(path.join(root, 'tsconfig.json'), '{ "files": ["m.ts"], "compilerOptions": { "experimentalDecorators": true } }');
fs.writeFileSync(file, `class A {
  save() {}
  run(b: B) {
    function inner(this: B) { this.save() }
    inner.call(b)
  }
}
class B { save() {} }
function both(a: A, b: B) { a.save(); b.save() }
function one(a: A) { a.save() }
declare const Deco: any
class C {
  @Deco
  save() {}
  go() { this.save() }
}
`);
// 偽の kenning: ANSWERS = { "A": [確定と言う行...], "B": [...] }
const fake = path.join(root, 'kenning');
fs.writeFileSync(fake, `#!${process.execPath}
const [cmd, , container] = process.argv.slice(2), f = ${JSON.stringify(file)}, at = { A: 2, B: 8, C: 14 };
if (cmd === 'search') for (const c in at) console.log(f + ':' + at[c] + '\\tpub method ' + c + '::save  (typescript)');
if (cmd === 'callers') {
  console.log(f + ':' + at[container] + '\\tpub method ' + container + '::save  (typescript)\\n  <- confirmed callers:');
  for (const l of JSON.parse(process.env.ANSWERS)[container] || []) console.log('    ' + f + ':' + l + '\\tin x\\tcode');
}
`, { mode: 0o755 });

let failed = 0;
const check = (what, answers, want) => {
  const r = cp.spawnSync(process.execPath, [path.join(__dirname, 'vs-tsc.cjs'), tsDir, root, 'tsconfig.json'],
    { encoding: 'utf8', env: { ...process.env, KENNING: fake, ANSWERS: JSON.stringify(answers) } });
  const [, , , confirmed, wrong, ambiguous] = r.stdout.split('|').map(x => x.replaceAll('*', '').trim());
  const got = [confirmed, wrong, ambiguous].map(Number);
  if (String(got) !== String(want)) { failed++; console.error(`FAILED ${what}: [confirmed, wrong, ambiguous] = ${got}, want ${want}\n${r.stderr}`); }
};
check('correct answers', { A: [10], B: [4] }, [2, 0, 0]);
check('same method name in another class of the same file', { A: [4] }, [1, 1, 0]);
check('two calls on one line, one of them answered', { A: [9] }, [1, 0, 1]);
check('two calls on one line, both given to A', { A: [9, 9] }, [2, 1, 1]);
check('a line without the call', { A: [1] }, [1, 1, 0]);
check('a decorated method', { C: [15] }, [1, 0, 0]);
fs.rmSync(root, { recursive: true });
if (failed) process.exit(1);
console.log('vs-tsc: the judge catches every planted mistake');
