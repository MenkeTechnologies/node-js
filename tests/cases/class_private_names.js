class A{#x=1; a(){return this.#x} #m(){return 'Am'} am(){return this.#m()}} class B extends A{#x=2; b(){return this.#x} #m(){return 'Bm'} bm(){return this.#m()}}
const b=new B; console.log(b.a(),b.b(),b.am(),b.bm(), b);
class Q{ '#str'=5; '#meth'(){return 1} } const q=new Q; console.log(q,q['#str'],q['#meth']());
const mk=()=>class{#z=1; static r(o){return o.#z}}; const K1=mk(),K2=mk(); console.log(K1.r(new K1)); try{console.log(K1.r(new K2))}catch(e){console.log(e.message)}
class M2 extends Map{ #hits=0; y=1; get(k){this.#hits++; return super.get(k)} get hits(){return this.#hits} } const m=new M2([['a',1]]); m.get('a'); try{console.log(m.hits,m, Object.keys(m));}catch(e){console.log(e.message)}
class E2 extends Error{ #c=4; get c(){return this.#c}} console.log(new E2('x').c);
class Ar extends Array{ #c=4; get c(){return this.#c}} console.log(new Ar(1,2).c);
class P2 extends Promise{ #c=4; get c(){return this.#c}} console.log(new P2(()=>{}).c);
console.log({'#a':1}); const o={}; o['#b']=2; console.log(Object.keys(o),JSON.stringify(o),'#b' in o, o.hasOwnProperty('#b')); for(const k in o)console.log(k);
const t2=f=>{try{console.log(f())}catch(e){console.log(e.name+': '+e.message)}};
class A9{#f=1;#m(){} get #g(){return 1} set #s(v){} static #sf=1; static #sm(){} static get #sg(){return 1} static set #ss(v){}
static rf(o){return o.#f} static wf(o){o.#f=2} static rm(o){return o.#m} static cm(o){return o.#m()} static wm(o){o.#m=1} static rg(o){return o.#g} static wg(o){o.#g=1} static rs(o){return o.#s} static ws(o){o.#s=1}
static rsf(o){return o.#sf} static wsf(o){o.#sf=3} static rsm(o){return o.#sm()} static wsm(o){o.#sm=1} static rsg(o){return o.#sg} static wsg(o){o.#sg=1} static rss(o){return o.#ss} static wss(o){o.#ss=1} static inn(o){return #m in o} static cf(o){return o.#f()} static cu(o){return o.x.#f} static inc(o){o.#f++;return o.#f} static d({a=1}){}}
const a=new A9;const ks=['rf','wf','rm','cm','wm','rg','wg','rs','ws','rsf','wsf','rsm','wsm','rsg','wsg','rss','wss','inn','cf','cu','inc'];
for(const k of ks){console.log(k);t2(()=>A9[k](a));t2(()=>A9[k]({}));t2(()=>A9[k](A9));t2(()=>A9[k](null));t2(()=>A9[k](5))}
const Anon=(()=>class{#m(){} static t(o){return o.#m()}})();t2(()=>Anon.t({}));
t2(()=>eval('class Q{#a;f(){delete this.#a}}'));t2(()=>eval('class Q{f(){this.#zz}}'));t2(()=>eval('#a in {}'));t2(()=>eval('class Q{#constructor}'));t2(()=>eval('class Q{#a; f(){ return super.#a}}'));t2(()=>eval('class Q extends (o=>o.#a) {#a}'));t2(()=>eval('({#a:1})'));t2(()=>eval('#a'));t2(()=>eval('class Q{#a; f({#a:x}){}}'));
class Ev{#q=3;r(){return eval('this.#q')} w(){eval('this.#q=8');return this.#q} bad(){return eval('this.#nope')} n(){return eval('(()=>{class I{#i=1;s(o){return o.#q+this.#i}} return new I})()').s(this)}} t2(()=>new Ev().r());t2(()=>new Ev().w());t2(()=>new Ev().bad());t2(()=>new Ev().n());
