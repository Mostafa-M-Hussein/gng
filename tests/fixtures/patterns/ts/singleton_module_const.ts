// Singleton: exported module-level `const` is the only instance ever created.
// The class itself is not exported, so callers can only use the shared instance.

class EventBus {
  private handlers: Map<string, Array<(p: unknown) => void>> = new Map();

  on(event: string, fn: (p: unknown) => void): void {
    const list = this.handlers.get(event) ?? [];
    list.push(fn);
    this.handlers.set(event, list);
  }

  emit(event: string, payload: unknown): void {
    for (const fn of this.handlers.get(event) ?? []) {
      fn(payload);
    }
  }
}

// The single shared instance — the module-level singleton.
export const eventBus = new EventBus();
