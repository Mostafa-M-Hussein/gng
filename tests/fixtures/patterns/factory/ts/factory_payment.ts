// TRUE FACTORY: PaymentProcessorFactory.from returns the abstract
// `PaymentProcessor` base type, picking a concrete gateway by provider id.

export abstract class PaymentProcessor {
  abstract charge(amountCents: number, currency: string): Promise<string>;
}

class StripeProcessor extends PaymentProcessor {
  constructor(private readonly key: string) {
    super();
  }
  async charge(amountCents: number, currency: string): Promise<string> {
    void [this.key, amountCents, currency];
    return "stripe_txn";
  }
}

class PaypalProcessor extends PaymentProcessor {
  async charge(amountCents: number, currency: string): Promise<string> {
    void [amountCents, currency];
    return "paypal_txn";
  }
}

class FawryProcessor extends PaymentProcessor {
  async charge(amountCents: number, currency: string): Promise<string> {
    void [amountCents, currency];
    return "fawry_txn";
  }
}

export class PaymentProcessorFactory {
  // Factory method: return type is the abstract base, not a concrete subclass.
  static from(provider: string, apiKey = ""): PaymentProcessor {
    switch (provider) {
      case "stripe":
        return new StripeProcessor(apiKey);
      case "paypal":
        return new PaypalProcessor();
      default:
        return new FawryProcessor();
    }
  }
}
