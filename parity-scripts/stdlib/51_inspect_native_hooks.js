// Native classes print through node's inspect hooks at every depth, subclasses
// included; a hook calling inspect() leaves the outer options alone, and a
// prototype never runs its own hook.
const util=require('util');
const o={URL:new URL("http://x"),AC:new AbortController,AS:new AbortController().signal,TE:new TextEncoder,TD:new TextDecoder,B:new Blob([]),F:new File([],"a",{lastModified:3}),EV:{type:new Event("a").type},ET:new EventTarget,H:new Headers(),USP:new URLSearchParams};
for(const k in o)console.log(k,util.inspect({a:o[k]},{depth:0}),util.inspect(o[k],{compact:false}),util.inspect([[o[k]]],{breakLength:30}));
class U extends URL{};class T extends TextEncoder{};class D extends TextDecoder{};class E extends EventTarget{constructor(){super();this.x=1}};
console.log(new U("http://x/"),new T(),new D(),new E());
class N{[util.inspect.custom](d,o,i){return 'N<'+i({deep:{a:{b:{c:{}}}}},{...o,compact:true,depth:1})+'>'}}
console.log(util.inspect({n:new N(),z:{y:{x:{w:{v:1}}}}},{depth:3}),util.inspect({n:[new N()],arr:Array(120).fill(1)},{maxArrayLength:2}));
console.log(URL.prototype===Object.getPrototypeOf(o.URL));
class Q{constructor(){this.v=1}[util.inspect.custom](){return 'Q'}};console.log(Q.prototype,Object.create(Q.prototype),[new Q]);
