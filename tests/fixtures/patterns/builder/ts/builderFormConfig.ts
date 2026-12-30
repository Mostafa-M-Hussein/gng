// True Builder: returns the builder type explicitly, terminal build() -> FormConfig.

export interface FieldConfig {
  name: string;
  type: string;
  required: boolean;
}

export interface FormConfig {
  action: string;
  method: string;
  fields: FieldConfig[];
}

export class FormConfigBuilder {
  private action = "/submit";
  private method = "POST";
  private fields: FieldConfig[] = [];

  action(action: string): FormConfigBuilder {
    this.action = action;
    return this;
  }

  method(method: string): FormConfigBuilder {
    this.method = method;
    return this;
  }

  field(name: string, type: string, required = false): FormConfigBuilder {
    this.fields.push({ name, type, required });
    return this;
  }

  // Terminal method producing the distinct `FormConfig` product.
  build(): FormConfig {
    return {
      action: this.action,
      method: this.method,
      fields: [...this.fields],
    };
  }
}
