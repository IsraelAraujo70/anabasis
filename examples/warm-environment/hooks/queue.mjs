// `lifecycle.reset` and `lifecycle.reset_reused`.
//
// `remove` throws the broker away, like `docker compose rm` does: right before `up`, which starts a
// new one. `purge` empties it and leaves it running: the service that was kept is connected to it,
// and `up` will not run.
import fs from 'node:fs';

if (process.argv[2] === 'purge') {
  const answer = await fetch(`http://127.0.0.1:${process.env.QUEUE_PORT}/purge`);
  if (!answer.ok) process.exit(1);
} else if (fs.existsSync(process.env.QUEUE_PID_FILE)) {
  try {
    process.kill(Number(fs.readFileSync(process.env.QUEUE_PID_FILE, 'utf8')), 'SIGKILL');
  } catch {}
  fs.unlinkSync(process.env.QUEUE_PID_FILE);
}
