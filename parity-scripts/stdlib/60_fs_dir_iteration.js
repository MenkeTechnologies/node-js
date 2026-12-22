// `fs.Dir` as an async iterable, and its closed state.
const fs = require('fs');
const os = require('os');
const path = require('path');
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'dir-'));
for (const n of ['a', 'b', 'c']) fs.writeFileSync(path.join(root, n), n);
const said = async (n, f) => { try { console.log(n, await f()); } catch (e) { console.log(n, e.name, e.code, e.message); } };
(async () => {
  const names = [];
  const dir = await fs.promises.opendir(root);
  for await (const e of dir) names.push(e.name + e.isFile());
  console.log(names.sort());
  await said('read after', () => dir.read());
  await said('close after', () => dir.close());
  await said('readSync after', () => dir.readSync());
  await said('closeSync after', () => dir.closeSync());
  const early = await fs.promises.opendir(root);
  for await (const e of early) { console.log(typeof e.name); break; }
  await said('early', () => early.close());
  const it = fs.opendirSync(root).entries();
  console.log(typeof it.next, (await it.next()).done, await it.return(5));
  const s = fs.opendirSync(root);
  let n = 0;
  while (s.readSync()) n++;
  console.log(n, s.readSync(), s.closeSync(), s.path === root);
  await said('twice', () => s.closeSync());
  fs.rmSync(root, { recursive: true });
})();
