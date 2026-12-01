/** The BullMQ queue of geocode jobs. BullMQ delivers a job at least once. */
export const GEOCODE_QUEUE = 'geocode';

export interface GeocodeJob {
  jobId: string;
}
