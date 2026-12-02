import { createApp } from './app.js';
import { buildServices } from './container.js';
import { createPrisma } from './db.js';
import { startExpiryWorker } from './worker.js';

const services = buildServices(createPrisma());
const port = Number(process.env.PORT ?? 3000);

createApp(services).listen(port, () => console.log(`orders api on :${port}`));
startExpiryWorker(services.expiry);
