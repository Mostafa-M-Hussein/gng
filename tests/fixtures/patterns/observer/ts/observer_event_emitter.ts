// True Observer: an EventEmitter with an array of listener callbacks,
// on() registers a listener, emit() iterates and invokes each.

type Listener = (payload: unknown) => void;

export class EventEmitter {
  // (1) collection of callbacks
  private listeners: Listener[] = [];

  // (2) register method
  on(listener: Listener): void {
    this.listeners.push(listener);
  }

  off(listener: Listener): void {
    this.listeners = this.listeners.filter((l) => l !== listener);
  }

  // (3) notify method that iterates
  emit(payload: unknown): void {
    for (const listener of this.listeners) {
      listener(payload);
    }
  }
}
