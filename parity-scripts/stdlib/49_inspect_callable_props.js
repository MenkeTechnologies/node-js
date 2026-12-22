// Own enumerable accessors of a function print as labels, in key order, and a
// value printed ahead of its braces is charged its own width on the line.
function f(){} const s=Symbol('s');
Object.defineProperty(f,s,{enumerable:true,configurable:true,get(){return 1}});console.log(f);
Object.defineProperty(f,'str',{enumerable:true,get(){return 1}});console.log(f);
f[Symbol('d')]=2;f.z=3;console.log(f);
const o={};Object.defineProperty(o,s,{enumerable:true,get(){return 1}});console.log(o);
class A{static get x(){return 1}};Object.defineProperty(A,s,{enumerable:true,get(){return 1},set(v){}});console.log(A);
const mk=(o,n)=>{o.aaaa='x'.repeat(n);return o};
for(const [k,f] of Object.entries({num:()=>Object(5),str:()=>Object('ab'),date:()=>new Date(0),re:()=>/a/g,sym:()=>Object(Symbol('q')),big:()=>Object(5n),bool:()=>Object(true),fn:()=>function f(){},cls:()=>class A{},cls2:()=>class A extends Map{},b:()=>(function f(){}).bind(1)})){
 const w=[];for(let n=20;n<75;n++){if(require('util').inspect(mk(f(),n)).includes('\n')){w.push(n);break}}console.log(k,w.join())}
