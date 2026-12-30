// NEGATIVE (god-object near-miss): a small focused class — one responsibility
// (a bounded counter), few fields, few methods, no coupling.

export class Counter {
  private value = 0;

  constructor(private readonly max: number) {}

  increment(): void {
    if (this.value < this.max) {
      this.value++;
    }
  }

  reset(): void {
    this.value = 0;
  }

  current(): number {
    return this.value;
  }
}
