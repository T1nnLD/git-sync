'use strict';
const http = require('http');
const rawPort = process.env.PORT || '3000';
if (!/^\d+$/.test(rawPort) || Number(rawPort) < 1 || Number(rawPort) > 65535) {
  throw new Error('PORT must be an integer in 1..65535');
}
const port = Number(rawPort);
const slot = process.env.GIT_SYNC_SLOT || 'standard';
const release = process.env.RELEASE_SHA || 'unknown';
let ready = true;
let stopping = false;
const server = http.createServer((req, res) => {
  if (req.url === '/health') {
    res.writeHead(ready ? 200 : 503, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
    res.end(JSON.stringify({ ready, slot, release }));
    return;
  }
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
  res.end('<!doctype html><html><head><title>Git sync demo</title></head><body><h1>Git sync Node.js demo</h1></body></html>');
});
server.listen(port, '127.0.0.1', () => console.log(`Listening on 127.0.0.1:${port}, slot=${slot}, release=${release}`));
function shutdown() {
  // Readiness and shutdown are independent: an unhealthy instance must still stop.
  if (stopping) return;
  stopping = true;
  ready = false;
  server.close(() => process.exit(0));
  setTimeout(() => process.exit(1), 10000).unref();
}
process.on('SIGTERM', shutdown);
process.on('SIGINT', shutdown);
