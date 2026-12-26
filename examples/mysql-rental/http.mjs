// What both services have in common: JSON in and out, and a route for each request.
import http from 'node:http';

export function serve(routes) {
  const server = http.createServer(async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const answer = (status, body) => {
      res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(body));
    };
    try {
      if (req.url === '/health') return answer(200, { ok: true });
      for (const [method, path, handle] of routes) {
        const found = req.method === method && req.url.match(path);
        if (found) return answer(...(await handle(found[1], text ? JSON.parse(text) : {})));
      }
      answer(404, { error: 'not_found' });
    } catch (e) {
      console.error(e);
      answer(500, { error: 'internal' });
    }
  });
  server.listen(process.env.PORT, '127.0.0.1');
}
