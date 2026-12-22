// The WHATWG classes print through node's own inspect hooks: a URL lists its
// components, URLSearchParams breaks long lists its own way, Headers keeps the
// name each header was first given, and AbortController/TextEncoder/
// TextDecoder render their state. A Response or Request body adds the
// Content-Type its extraction yields.
const util = require("util");
const u = new URL("https://u:p@ex.com:8080/a/b?x=1&y=2#h");
console.log(u);
console.log([u], { u });
console.log({ a: { b: { c: new URL("http://x") } } });
console.log(util.inspect(new URL("http://x/?q=1"), { depth: 0 }));
const p = new URLSearchParams("aaaaaaaaaa=bbbbbbbbbbbbbbbbbbbb&cccccccccccccc=dddddddddddddddddddd&eeeeeeeeee=ffffffffffffffffffffffff&g=h");
console.log(p);
console.log({ x: { p } });
console.log({ a: { b: { c: new URLSearchParams("a=1") } } });

const h = new Headers({ a: "1", B: "x" });
h.append("X-B", "1"); h.append("x-b", "3"); h.set("Content-Type", "text/html");
console.log(h, new Headers(), new Headers([["set-cookie", "a"], ["set-cookie", "b"]]));
h.delete("x-B"); h.append("x-B", "n");
console.log(h, new Headers(h));

const ac = new AbortController();
for (const d of [-1, 0, 1, 2, null]) {
  console.log(d, util.inspect({ x: ac }, { depth: d }), util.inspect(ac, { depth: d }),
    util.inspect(ac.signal, { depth: d }), util.inspect(new TextEncoder(), { depth: d }),
    util.inspect({ a: { b: new TextDecoder() } }, { depth: d }),
    util.inspect({ a: { b: new Headers({ q: "1" }) } }, { depth: d }));
}
ac.abort();
console.log(ac, new TextDecoder("latin1", { fatal: true }), new WeakRef({}));

console.log(new Response("hi").headers.get("content-type"),
  new Response(new URLSearchParams("a=1")).headers.get("content-type"),
  new Response(new Blob(["x"], { type: "text/x" })).headers.get("content-type"),
  new Response(null).headers.get("content-type"),
  new Response(new Uint8Array(1)).headers.get("content-type"),
  new Response("hi", { headers: { "content-type": "own" } }).headers.get("content-type"));
console.log(new Request("http://a/", { method: "POST", body: "x" }).headers);
