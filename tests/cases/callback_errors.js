for(const v of [2,null,"s",{},[1],true,Symbol("q"),1n])for(const f of [()=>[1].map(v),()=>Array.from([1],v)])try{f();console.log('ok')}catch(e){console.log(e.message)}
for(const v of [Symbol.for("a"),undefined,1,'s',1n])for(const f of [()=>new WeakRef(v),()=>new WeakSet([v]),()=>new WeakMap([[v,1]]),()=>new FinalizationRegistry(()=>{}).register(v)])try{f();console.log('ok')}catch(e){console.log(e.message)};const s=Symbol('a');console.log(new WeakRef(s).deref()===s,new WeakSet([s]).has(s),new FinalizationRegistry(()=>{}).register(s));
for(const m of ["map","forEach","filter","some","find","reduce","sort","flatMap","findLast"])try{[1,2][m](2)}catch(e){console.log(m,e.message)}
try{String.raw()}catch(e){console.log(e.message)}
try{Object.freeze([1]).push(2)}catch(e){console.log(e.message)}

const t3=f=>{try{console.log(f())}catch(e){console.log(e.message)}};
const ms=['map','forEach','filter','some','every','find','findIndex','findLast','findLastIndex','flatMap','reduce','reduceRight'];
for(const m of ms){t3(()=>[][m](5));t3(()=>[1][m]({}));t3(()=>[1][m]());t3(()=>new Uint8Array(0)[m]?.(5));t3(()=>Array.prototype[m].call({length:0},null))}
for(const v of [5,'s',null,undefined,true,{},{a:1},[1],Symbol('q'),1n,/x/,new Date(0),new Map]){t3(()=>v());t3(()=>({v}).v());t3(()=>({get:v}).get());t3(()=>[1].map(v))}
t3(()=>({a:1})());t3(()=>({})());t3(()=>new ({a:1})());t3(()=>nope());t3(()=>[1,2]());t3(()=>'s'());t3(()=>5());t3(()=>null());
