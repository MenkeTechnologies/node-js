// A body supplies its own Content-Type unless the caller names one, and a
// URLSearchParams body is sent urlencoded.
const h=new Headers({'X-A':'1'});h.set('x-a','2');console.log(h,[...h]);
const http=require('http');
const s=http.createServer((q,r)=>{let b='';q.on('data',c=>b+=c);q.on('end',()=>{r.setHeader('X-Got',q.headers['content-type']||'none');r.end(q.method+b)})}).listen(0,async()=>{
 const u='http://127.0.0.1:'+s.address().port;
 for(const body of ['s',new URLSearchParams({a:'1'}),new Blob(['b'],{type:'text/q'}),Buffer.from('c')]){const r=await fetch(u,{method:'POST',body});console.log(r.status,r.headers.get('x-got'),await r.text())}
 const r=await fetch(new Request(u,{method:'PUT',body:'zz',headers:{'Content-Type':'a/b'}}));console.log(r.headers.get('x-got'),await r.text(),r.type);
 s.close()});
console.log(new File(['a'],'n',{lastModified:5}).lastModified,typeof new File([],'x').lastModified,new Response('a').type);
