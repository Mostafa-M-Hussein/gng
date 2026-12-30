// TRUE STRATEGY: NavAgent holds a single PathStrategy interface field (setter-injected) and delegates.

export interface PathStrategy {
  route(from: string, to: string): string[];
  name(): string;
}

export class AStarStrategy implements PathStrategy {
  route(from: string, to: string): string[] {
    return [from, "*", to];
  }
  name(): string {
    return "a-star";
  }
}

export class DijkstraStrategy implements PathStrategy {
  route(from: string, to: string): string[] {
    return [from, "d", to];
  }
  name(): string {
    return "dijkstra";
  }
}

// Context: a SINGLE path strategy field, injected via setter, delegated to.
export class NavAgent {
  private strategy: PathStrategy;

  constructor(initial: PathStrategy) {
    this.strategy = initial;
  }

  setStrategy(strategy: PathStrategy): void {
    this.strategy = strategy;
  }

  navigate(from: string, to: string): string[] {
    return this.strategy.route(from, to);
  }

  activeStrategy(): string {
    return this.strategy.name();
  }
}
