// True Observer: classic Subject holding an array of Observer interface
// instances; addObserver() registers, notify() iterates and updates each.

export interface Observer {
  update(value: number): void;
}

export class Subject {
  // (1) collection of interface instances
  private observers: Observer[] = [];
  private value = 0;

  // (2) register method
  addObserver(observer: Observer): void {
    this.observers.push(observer);
  }

  removeObserver(observer: Observer): void {
    this.observers = this.observers.filter((o) => o !== observer);
  }

  setValue(value: number): void {
    this.value = value;
    this.notify();
  }

  // (3) notify method that iterates
  notify(): void {
    for (const observer of this.observers) {
      observer.update(this.value);
    }
  }
}
