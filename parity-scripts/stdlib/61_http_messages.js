// `req` and `res` as node's IncomingMessage: a Readable, read in every form.
const http = require('http');
const net = require('net');
const { pipeline, Readable } = require('stream');
const { text } = require('stream/consumers');
const tick = () => new Promise((r) => setTimeout(r, 20));
const server = http.createServer(async (req, res) => {
  try {
    switch (req.url) {
      case '/iterate': {
        let body = '';
        for await (const chunk of req) body += chunk;
        return res.end(`iterated ${body}`);
      }
      case '/late': {
        await tick();
        const parts = [];
        req.on('data', (c) => parts.push(c)).on('end', () => res.end(`late ${Buffer.concat(parts)}`));
        return;
      }
      case '/pipe': return void req.pipe(res);
      case '/consume': return res.end(`consumed ${await text(req)}`);
      case '/encoding': {
        req.setEncoding('hex');
        req.on('readable', () => { let c; while ((c = req.read()) !== null) res.write(typeof c + c); });
        return void req.on('end', () => res.end());
      }
      case '/headers': {
        res.setHeader('Set-Cookie', ['a=1', 'b=2']);
        const { headers } = req;
        return res.end(JSON.stringify([headers['x-dup'], headers.cookie, headers['user-agent'],
                                       req.headersDistinct['x-dup'], req.httpVersionMajor, req.method]));
      }
      case '/shape':
        return res.end(JSON.stringify([req instanceof Readable, req instanceof http.IncomingMessage, req.constructor.name,
                                       req.complete, req.socket === req.connection, typeof req.socket.remoteAddress, req.statusCode]));
    }
  } catch (e) { res.end(`${e}`); }
});
const post = (path, body, options = {}) => new Promise((resolve, reject) => {
  const req = http.request({ port: server.address().port, path, method: 'POST', ...options }, async (res) => {
    let out = '';
    for await (const chunk of res) out += chunk;
    resolve([res.statusCode, out, res.headers['set-cookie'], res.complete]);
  });
  req.on('error', reject);
  req.end(body);
});
const raw = (request) => new Promise((resolve) => {
  let out = '';
  const socket = net.connect(server.address().port, () => socket.write(request));
  socket.on('data', (d) => { out += d; if (/\r\n\r\n.+/s.test(out)) { resolve(out.split('\r\n\r\n')[1]); socket.destroy(); } });
});
server.listen(0, async () => {
  for (const path of ['/iterate', '/late', '/pipe', '/consume', '/encoding', '/shape'])
    console.log(path, await post(path, 'hello'));
  console.log(await post('/iterate', ''));
  console.log(await raw('POST /headers HTTP/1.1\r\nHost: x\r\nX-Dup: 1\r\nx-dup: 2\r\nCookie: a=b\r\nCookie: c=d\r\nUser-Agent: one\r\nUser-Agent: two\r\nContent-Length: 0\r\n\r\n'));
  console.log((await post('/headers', '', { headers: { 'x-dup': 'q' } }))[2]);
  console.log(await raw('POST /iterate HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;x=y\r\n world\r\n0\r\nT: 1\r\n\r\n'));
  server.close();
  server.closeAllConnections?.();
});
// A response header keeps the value it was given; an array is one line per item.
const kept = http.createServer((req, res) => {
  res.setHeader('X-Num', 5);
  res.setHeader('Link', ['<a>', '<b>']);
  console.log(res.getHeader('x-num'), res.getHeader('link'), res.getHeaders().link, res.getHeaderNames());
  res.writeHead(201, { 'X-Two': ['p', 'q'] });
  res.end('ok');
});
server.on('close', () => kept.listen(0, () => http.get({ port: kept.address().port }, (res) => {
  console.log(res.statusCode, res.headers.link, res.headers['x-two'], res.rawHeaders.slice(0, 10));
  res.resume().on('end', () => { kept.close(); kept.closeAllConnections?.(); });
})));
