const g=function(){return this.constructor.name+'!'};
for(const o of [[],new Map,new Set,new Date(0),/a/,new WeakMap,Promise.resolve(),new Uint8Array(1),new ArrayBuffer(2),Object(1),new Error('x'),()=>{},class Cl{},Symbol,new WeakSet,Buffer.from('a'),new DataView(new ArrayBuffer(1)),new WeakRef({}),new URL('http://a'),new Proxy({},{})]){let r;try{o.zz=g;r=o.zz()}catch(e){r=e.message}let s;try{o.toString=()=>'own';s=o.toString()+`${o}`}catch(e){s=e.message}console.log(r,s)}
const m=new Map([[1,2]]);m.get=function(k){return 'G'+Map.prototype.get.call(this,k)};console.log(m.get(1));const p=Promise.resolve(1);p.then=()=>'T';console.log(p.then());
class A{} class B extends A{}
console.log(A.constructor===Function, B.constructor.name, (()=>1).constructor.name,(async()=>1).constructor.name,(function*(){}).constructor.name, Map.constructor.name, (function(){}).bind().constructor.name, A.constructor.constructor===Function);
