const fs=require('fs');// node scripts/bench/grep-trigram-report.js DIR [EXTRA_CONFIG ...]: C/D/E (+ extras) per corpus, mismatches vs A (else C), cold opens.
const O=process.argv[2];
const load=(f)=>{try{return JSON.parse(fs.readFileSync(f,'utf8'))}catch{return null}};
const pct=(xs,p)=>{const s=[...xs].sort((a,b)=>a-b);return s[Math.min(s.length-1,Math.ceil(p*s.length)-1)]};
const f1=(x)=>x==null?'-':x.toFixed(1);
const extra=process.argv.slice(3); // extra configs e.g. F
for (const c of ['brain','django','vscode']) {
  const R={A:load(`${O}/${c}-A.json`),C:load(`${O}/${c}-C.json`),D:load(`${O}/${c}-D.json`),E:load(`${O}/${c}-E.json`),Cn:load(`${O}/cn/${c}-Cn.json`)};
  for (const x of extra) R[x]=load(`${O}/${c}-${x}.json`);
  const cfgs=Object.keys(R).filter(k=>R[k]);
  console.log(`\n## ${c}\n\n| config | index ms | db MiB | p50 | p95 | max | sum |\n|---|---|---|---|---|---|---|`);
  for (const k of cfgs){const ms=R[k].rows.map(r=>r.ms);console.log(`| ${k} | ${R[k].indexMs} | ${R[k].dbBytes?(R[k].dbBytes/2**20).toFixed(1):'-'} | ${f1(pct(ms,.5))} | ${f1(pct(ms,.95))} | ${f1(Math.max(...ms))} | ${f1(ms.reduce((a,b)=>a+b,0))} |`)}
  const ref=R.A?'A':'C';
  for (const k of cfgs){ if(k===ref) continue; let mm=0; R[k].rows.forEach((x,i)=>{const a=R[ref].rows[i]; if(JSON.stringify(a.total)!==JSON.stringify(x.total)||JSON.stringify(a.hits)!==JSON.stringify(x.hits)){mm++;console.log(`MISMATCH ${k} vs ${ref}: ${x.pattern}`)}}); console.log(`${k} vs ${ref}: ${mm} mismatches / ${R[k].rows.length}`)}
  const last=extra.length?extra[extra.length-1]:'E';
  console.log(`\n| query | C | D | E |${extra.map(x=>` ${x} |`).join('')} E via | cand C/D/E${extra.map(x=>'/'+x).join('')} | true files | E tri keys/unv/pend |${extra.length?` ${last} word |`:''}`);
  console.log('|---|---|---|---|'+extra.map(()=>'---|').join('')+'---|---|---|---|'+(extra.length?'---|':''));
  R.E.rows.forEach((x,i)=>{const g=(k)=>R[k]?R[k].rows[i]:null;const t=x.tri;
    console.log(`| ${x.kind} \`${x.pattern.replace(/\|/g,'\\|')}\`${x.opts.caseSensitive?' cs='+x.opts.caseSensitive:''}${x.opts.regex?' re':''} | ${f1(g('C')?.ms)} | ${f1(g('D')?.ms)} | ${f1(x.ms)} |${extra.map(k=>` ${f1(g(k)?.ms)} |`).join('')} ${x.via} | ${[g('C'),g('D'),x,...extra.map(g)].map(r=>r?r.candidates:'-').join('/')} | ${x.total.files} | ${t?`${t.keys}/${t.unvouched}/${t.pending}`:'-'} |${extra.length?` ${g(last)?.tri?.word??'-'} |`:''}`)});
}
for (const c of ['brain','django','vscode']) for (const k of ['E','Cn']) { const xs=[1,2,3].map(i=>load(`${O}/cold/${c}-${k}-${i}.json`)).filter(Boolean); if(!xs.length) continue;
  const m=(f)=>pct(xs.map(f),.5); console.log(`cold ${c} ${k}: open ${f1(m(x=>x.openMs))} ms, first grep ${f1(m(x=>x.firstGrepMs))} ms (via ${xs[0].via1}, cand ${xs[0].cand1}), open→first ${f1(m(x=>x.openToFirstGrepMs))} ms, after refresh ${f1(m(x=>x.grepAfterRefreshMs))} ms`); }
