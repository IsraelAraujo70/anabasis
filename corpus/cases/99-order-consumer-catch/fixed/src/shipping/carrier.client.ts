import { Injectable } from '@nestjs/common';

export interface Parcel {
  trackingCode: string;
}

/** The carrier's HTTP API. A timeout or a 5xx here throws. */
@Injectable()
export class CarrierClient {
  private readonly baseUrl = process.env.CARRIER_URL ?? 'https://carrier.invalid';

  async book(orderId: string): Promise<Parcel> {
    const response = await fetch(`${this.baseUrl}/parcels`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ reference: orderId }),
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`carrier answered ${response.status}`);
    }
    return (await response.json()) as Parcel;
  }
}
