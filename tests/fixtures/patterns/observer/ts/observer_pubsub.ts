// True Observer: a topic-keyed PubSub where each topic maps to an array of
// handler callbacks; subscribe() registers, broadcast() iterates per topic.

type Handler = (message: string) => void;

export class PubSub {
  // (1) collection of callbacks (per topic)
  private topics: Map<string, Handler[]> = new Map();

  // (2) register method
  subscribe(topic: string, handler: Handler): void {
    const list = this.topics.get(topic) ?? [];
    list.push(handler);
    this.topics.set(topic, list);
  }

  // (3) notify method that iterates the collection for a topic
  broadcast(topic: string, message: string): void {
    const list = this.topics.get(topic);
    if (!list) return;
    for (const handler of list) {
      handler(message);
    }
  }
}
