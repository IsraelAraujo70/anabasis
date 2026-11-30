import { Body, ConflictException, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
import { moveShipment } from './shipment-transitions.js';

@Controller('shipments')
export class ShipmentsController {
  constructor(private readonly prisma: PrismaService) {}

  /** Called when a label is printed. Printing again for the same tracking code is harmless. */
  @Post()
  create(@Body() body: { orderRef: string; trackingCode: string }) {
    return this.prisma.shipment.upsert({
      where: { trackingCode: body.trackingCode },
      create: { orderRef: body.orderRef, trackingCode: body.trackingCode, status: 'LABEL_CREATED' },
      update: {},
    });
  }

  /** Support gave up on finding the parcel. */
  @Post(':trackingCode/lost')
  @HttpCode(204)
  async markLost(@Param('trackingCode') trackingCode: string) {
    if (!(await moveShipment(this.prisma, trackingCode, 'LOST'))) {
      throw new ConflictException(`shipment ${trackingCode} is not in transit`);
    }
  }
}
