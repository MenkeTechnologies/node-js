// A class keeps its own name and length when it extends a plain function.
function Base(a, b) {}
class A extends Base {}
class B extends A { constructor(x) { super(); } }
console.log(A.name, B.name, A.length, B.length, new B().constructor.name);
class C extends Base { static name = 'own'; }
console.log(C.name, Object.getOwnPropertyDescriptor(B, 'name'));
