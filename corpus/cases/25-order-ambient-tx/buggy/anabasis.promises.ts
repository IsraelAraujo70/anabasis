import type { Product } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

promise<Product>('stock-never-negative', (p) => p.stock >= 0);
