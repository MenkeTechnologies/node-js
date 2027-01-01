const f=(u)=>{try{u.length=5}catch(e){console.log(e.message)};u.foo='x';Object.defineProperty(u,'h',{value:1,configurable:true});u[Symbol('s')]=2;console.log(u,Object.keys(u),Object.getOwnPropertyNames(u),Reflect.ownKeys(u),JSON.stringify(u),u.length,{...u});delete u.foo;console.log(u.foo,Object.keys(u),'foo' in u)};
f(new Uint8Array(2));f(Buffer.from('ab'));f(new Float64Array(0));
for(const k in Object.assign(new Int8Array(1),{z:1}))console.log(k);

for (const [o,k] of [[new Uint8Array(2),'length'],[new Uint8Array(2),'buffer'],[Buffer.from('ab'),'length'],[new DataView(new ArrayBuffer(1)),'byteLength'],[new ArrayBuffer(2),'byteLength'],[new Map,'size'],[new Set,'size']]) try{(function(){'use strict';o[k]=1})();console.log('ok')}catch(e){console.log(e.message)}
