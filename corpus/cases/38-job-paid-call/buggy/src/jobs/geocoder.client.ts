import { Injectable } from '@nestjs/common';

export interface GeocodeRequest {
  jobId: string;
  attempt: number;
  address: string;
}

export type GeocodeResult = { ok: true; lat: number; lng: number } | { ok: false };

/** The geocoding provider. Every call is billed, whatever it answers. */
@Injectable()
export class GeocoderClient {
  async geocode(request: GeocodeRequest): Promise<GeocodeResult> {
    const response = await fetch(process.env.GEOCODER_URL ?? 'https://geocoder.invalid/v1/geocode', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ address: request.address, reference: `${request.jobId}/${request.attempt}` }),
    }).catch(() => undefined);
    if (!response?.ok) return { ok: false };
    const body = (await response.json()) as { lat: number; lng: number };
    return { ok: true, lat: body.lat, lng: body.lng };
  }
}
