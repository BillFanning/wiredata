// Run against an extracted archive. Only its executables and files may
// supply the help text, user guide, links and packaged example.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {readFileSync,statSync,readdirSync} from 'node:fs';
import {resolve,sep} from 'node:path';

const root=resolve(process.argv[2]);
const exe=process.platform==='win32'?'.exe':'';
function inside(path) {
    const file=resolve(root,path);
    assert(file.startsWith(root+sep), 'path escapes package: '+path);
    assert(statSync(file).isFile() && statSync(file).size>0, 'missing or empty: '+path);
    return file;
}
for (const name of ['talker','listener','talker-gui','listener-gui','linemon']) inside(name+exe);
// A clean Windows has no VCRUNTIME140.dll; .cargo/config.toml builds it in.
if(exe) for (const name of ['talker','listener','talker-gui','listener-gui','linemon']) {
    assert(!/vcruntime140/i.test(readFileSync(inside(name+exe),'latin1')), name+' needs VCRUNTIME140.dll');
}
for (const name of ['LICENSE-APACHE','LICENSE-MIT']) inside(name);
const guide=readFileSync(inside('README.md'),'utf8');
for(const [,url] of guide.matchAll(/\]\(([^)]+)\)/g)) {
    if(!url.startsWith('https://')) inside(url.split('#')[0]);
}
const sample='profiles/profile.example.toml';
assert(guide.includes(']('+sample+')'));
assert.deepEqual(readdirSync(resolve(root,'profiles')),['profile.example.toml']);
// The same bytes must pass the profile loader and schema round trip in CI.
assert.deepEqual(readFileSync(inside(sample)),readFileSync(new URL('../talker/'+sample,import.meta.url)));
for(const name of ['listener','talker']){
    const help=execFileSync(inside(name+exe),['--help'],{cwd:root,encoding:'utf8',timeout:15000});
    assert(help.includes('--help'));
    if(name==='talker')assert(help.includes(' '+sample), 'help must name the packaged profile');
}
console.log('Verified package',root);
