import { Injectable } from '@nestjs/common';

/** The card gateway's HTTP API. A timeout or a 5xx here throws. */
@Injectable()
export class GatewayClient {
  private readonly baseUrl = process.env.GATEWAY_URL ?? 'https://gateway.invalid';

  capture(gatewayRef: string, amount: number): Promise<void> {
    return this.send(`/authorizations/${gatewayRef}/capture`, { amount });
  }

  void(gatewayRef: string): Promise<void> {
    return this.send(`/authorizations/${gatewayRef}/void`, {});
  }

  refund(gatewayRef: string, amount: number): Promise<void> {
    return this.send(`/captures/${gatewayRef}/refund`, { amount });
  }

  private async send(path: string, body: object): Promise<void> {
    const response = await fetch(`${this.baseUrl}${path}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`gateway answered ${response.status}`);
    }
  }
}
