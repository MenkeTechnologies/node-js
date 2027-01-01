class Base{hi(){return 'B'} static s(){return 'sB'} get g(){return 1}}
const mk=(B)=>class X extends B{ hi(){return 'X'+super.hi()} static s(){return 'x'+super.s()} get g(){return super.g+1}};
try{const Y=mk(mk(Base)); console.log(new Y().hi(),Y.s(),new Y().g);}catch(e){console.log(e.message)}
function f(){class A{m(){return 'first'}} class B extends A{m(){return super.m()+1}} return B}
function g(){class A{m(){return 'second'}} class B extends A{m(){return super.m()+2}} return B}
const B1=f(),B2=g(); console.log(new B1().m(),new B2().m());
const Ts=(B)=>class extends B{ts(){return 'ts'+(super.ts?.()??'')}}; const Lg=(B)=>class extends B{ts(){return 'lg'+super.ts()}};
class Z extends Lg(Ts(Object)){} console.log(new Z().ts());
class P{foo(){return 'pf'}} class Q extends P{foo(){return 'qf'} a=super.foo(); static s=super.name; b=()=>super.foo(); c(){return [this.a,this.b(),Q.s]}} console.log(new Q().c());
class V extends P{m(){return [super.foo?.(), super.none?.(), super['foo']?.()]}} console.log(new V().m());
