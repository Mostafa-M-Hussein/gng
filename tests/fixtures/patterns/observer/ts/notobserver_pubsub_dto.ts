// NEGATIVE: a pub/sub-NAMED data object (DTO) with fields only. No register
// method, no notify method, no listener collection. Just a message envelope.

export class PubSubMessage {
  topic: string;
  payload: unknown;
  publishedAt: number;
  publisherId: string;

  constructor(topic: string, payload: unknown, publisherId: string) {
    this.topic = topic;
    this.payload = payload;
    this.publisherId = publisherId;
    this.publishedAt = Date.now();
  }

  // only serialization helpers — no subscribe, no notify, no observers
  toJSON(): Record<string, unknown> {
    return {
      topic: this.topic,
      payload: this.payload,
      publishedAt: this.publishedAt,
      publisherId: this.publisherId,
    };
  }
}
