// NEGATIVE (singleton near-miss): an instance field named `instance` and a static
// counter, but every `new Particle()` is a distinct object — no single shared one.

export class Particle {
  private static count = 0;

  // Per-object id, not a global single instance.
  readonly instance: number;
  x = 0;
  y = 0;

  // Public constructor — produces a brand new particle every time.
  constructor() {
    this.instance = Particle.count++;
  }

  move(dx: number, dy: number): void {
    this.x += dx;
    this.y += dy;
  }
}
