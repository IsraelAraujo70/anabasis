// `lifecycle.down`: stops the service and the broker started by `up`.
import fs from 'node:fs';

for (const pidFile of [process.env.API_PID_FILE, process.env.QUEUE_PID_FILE]) {
  if (!pidFile || !fs.existsSync(pidFile)) continue;
  const pid = Number(fs.readFileSync(pidFile, 'utf8').trim());
  if (Number.isInteger(pid) && pid > 0) {
    try {
      process.kill(pid, 'SIGTERM');
    } catch {}
  }
  try {
    fs.unlinkSync(pidFile);
  } catch {}
}
