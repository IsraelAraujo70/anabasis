// `lifecycle.down`: stops the service started by `up`.
import fs from 'node:fs';

const pidFile = process.env.API_PID_FILE;
if (pidFile && fs.existsSync(pidFile)) {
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
