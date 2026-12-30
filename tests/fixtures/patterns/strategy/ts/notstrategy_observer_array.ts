// NEGATIVE (Observer overlap, TS): holds an ARRAY of interface objects and broadcasts to all.
// A collection of handlers is Observer-shaped, NOT a single-strategy context.

export interface Subscriber {
  notify(message: string): void;
}

export class EmailSubscriber implements Subscriber {
  notify(message: string): void {
    void message;
  }
}

export class SmsSubscriber implements Subscriber {
  notify(message: string): void {
    void message;
  }
}

// NOT a strategy: an array of interface objects, all notified on each publish.
export class Notifier {
  private subscribers: Subscriber[] = [];

  add(subscriber: Subscriber): void {
    this.subscribers.push(subscriber);
  }

  broadcast(message: string): void {
    for (const sub of this.subscribers) {
      sub.notify(message);
    }
  }
}
