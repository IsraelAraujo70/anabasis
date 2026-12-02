import type { PaymentMethod } from '../../generated/prisma/enums.js';
import { cardCapture } from './card.capture.js';
import type { CaptureStrategy } from './capture-strategy.js';
import { transferCapture } from './transfer.capture.js';
import { walletCapture } from './wallet.capture.js';

export const CAPTURE_STRATEGIES: Record<PaymentMethod, CaptureStrategy> = {
  CARD: cardCapture,
  BANK_TRANSFER: transferCapture,
  WALLET: walletCapture,
};
