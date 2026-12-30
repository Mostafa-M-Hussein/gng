// True Observer: a reactive store holding an array of subscriber callbacks,
// subscribe() registers, and setState publishes to all subscribers.

type Subscriber<S> = (state: S) => void;

export class Store<S> {
  // (1) collection of callbacks
  private subscribers: Array<Subscriber<S>> = [];
  private state: S;

  constructor(initial: S) {
    this.state = initial;
  }

  // (2) register method
  subscribe(subscriber: Subscriber<S>): () => void {
    this.subscribers.push(subscriber);
    return () => {
      this.subscribers = this.subscribers.filter((s) => s !== subscriber);
    };
  }

  setState(next: S): void {
    this.state = next;
    this.publish();
  }

  // (3) notify method that iterates
  private publish(): void {
    for (const subscriber of this.subscribers) {
      subscriber(this.state);
    }
  }
}
