// TRUE STRATEGY: Cart holds a single DiscountStrategy interface field and delegates pricing to it.

export interface DiscountStrategy {
  apply(subtotalCents: number): number;
  code(): string;
}

export class NoDiscount implements DiscountStrategy {
  apply(subtotalCents: number): number {
    return subtotalCents;
  }
  code(): string {
    return "none";
  }
}

export class PercentageDiscount implements DiscountStrategy {
  constructor(private readonly percent: number) {}
  apply(subtotalCents: number): number {
    return Math.round(subtotalCents * (1 - this.percent / 100));
  }
  code(): string {
    return `pct-${this.percent}`;
  }
}

// Context: a SINGLE discount strategy, injected via constructor, delegated to on checkout.
export class Cart {
  private discount: DiscountStrategy;
  private items: number[] = [];

  constructor(discount: DiscountStrategy) {
    this.discount = discount;
  }

  setDiscount(discount: DiscountStrategy): void {
    this.discount = discount;
  }

  addItem(priceCents: number): void {
    this.items.push(priceCents);
  }

  total(): number {
    const subtotal = this.items.reduce((a, b) => a + b, 0);
    return this.discount.apply(subtotal);
  }
}
