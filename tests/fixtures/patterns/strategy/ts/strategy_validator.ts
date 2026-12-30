// TRUE STRATEGY: FormField holds a single ValidationStrategy (abstract class) field and delegates.

export abstract class ValidationStrategy {
  abstract validate(value: string): string | null;
  abstract id(): string;
}

export class RequiredRule extends ValidationStrategy {
  validate(value: string): string | null {
    return value.trim().length === 0 ? "required" : null;
  }
  id(): string {
    return "required";
  }
}

export class EmailRule extends ValidationStrategy {
  validate(value: string): string | null {
    return value.includes("@") ? null : "invalid-email";
  }
  id(): string {
    return "email";
  }
}

// Context: a SINGLE validation strategy behind the abstract type, delegated to.
export class FormField {
  private rule: ValidationStrategy;
  public lastError: string | null = null;

  constructor(rule: ValidationStrategy) {
    this.rule = rule;
  }

  useRule(rule: ValidationStrategy): void {
    this.rule = rule;
  }

  check(value: string): boolean {
    this.lastError = this.rule.validate(value);
    return this.lastError === null;
  }
}
