// Tiny HTTP service that takes a few seconds to come up, like a real backend booting
// (loading config, warming caches, connecting to dependencies).
import fs from 'node:fs';
import http from 'node:http';

const port = Number(process.env.API_PORT);
const bootMs = Number(process.env.API_BOOT_MS ?? 3000);
const logFile = process.env.API_LOG_FILE;

// Process memory: anabasis cannot reset this between specs when the environment is reused.
let hits = 0;

function log(line) {
  fs.appendFileSync(logFile, `${line}\n`);
}

// True the first time `name` is asked for, false ever after. The memory is a file next to the
// log, not the process, so it survives restarts: this is intermittent behavior of the product,
// not state anabasis could (or should) reset between specs.
function firstTime(name) {
  const marker = `${logFile}.once-${name}`;
  if (fs.existsSync(marker)) return false;
  fs.writeFileSync(marker, '');
  return true;
}

setTimeout(() => {
  http
    .createServer((req, res) => {
      res.setHeader('content-type', 'application/json');
      if (req.url === '/health') {
        res.end('{"ok":true}');
      } else if (req.url === '/info') {
        res.end(JSON.stringify({ service: 'warm-example', pid: process.pid }));
      } else if (req.url === '/hits') {
        hits += 1;
        res.end(JSON.stringify({ hits }));
      } else if (req.url === '/crash') {
        // A request that takes the whole service down (used by the cause tests).
        req.socket.destroy();
        process.exit(1);
      } else if (req.url === '/crash-once') {
        // Takes the service down on the first call ever, answers 200 afterwards.
        if (firstTime('crash')) {
          req.socket.destroy();
          process.exit(1);
        }
        res.end('{"ok":true}');
      } else if (req.url === '/coin') {
        // An intermittent bug: 500 on the first call ever, 200 afterwards.
        if (firstTime('coin')) {
          res.statusCode = 500;
          res.end('{"error":"unlucky"}');
        } else {
          res.end('{"ok":true}');
        }
      } else if (req.url === '/hangup') {
        // Drops this one connection and keeps running.
        req.socket.destroy();
      } else if (req.url === '/boom') {
        res.statusCode = 500;
        res.end('{"error":"internal"}');
      } else if (req.url.startsWith('/mark/')) {
        log(`marker:${req.url.slice('/mark/'.length)}`);
        res.end('{"ok":true}');
      } else {
        res.statusCode = 404;
        res.end('{"error":"not found"}');
      }
    })
    .listen(port, '127.0.0.1');
}, bootMs);
