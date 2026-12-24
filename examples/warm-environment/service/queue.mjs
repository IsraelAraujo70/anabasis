// A tiny message broker in its own process, standing in for Kafka or RabbitMQ: what is pushed stays
// here until the service takes it.
import http from 'node:http';

let messages = [];

http
  .createServer((req, res) => {
    const [, action, message] = req.url.split('/');
    if (action === 'push') messages.push(message);
    if (action === 'purge') messages = [];
    res.end(action === 'pop' ? (messages.shift() ?? '') : '');
  })
  .listen(Number(process.env.QUEUE_PORT), '127.0.0.1');
