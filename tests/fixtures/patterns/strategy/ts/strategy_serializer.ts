// TRUE STRATEGY: ExportService holds a single Serializer interface field and delegates encoding.

export interface Serializer {
  serialize(data: Record<string, unknown>): string;
  contentType(): string;
}

export class JsonSerializer implements Serializer {
  serialize(data: Record<string, unknown>): string {
    return JSON.stringify(data);
  }
  contentType(): string {
    return "application/json";
  }
}

export class CsvSerializer implements Serializer {
  serialize(data: Record<string, unknown>): string {
    const keys = Object.keys(data);
    return keys.join(",") + "\n" + keys.map((k) => String(data[k])).join(",");
  }
  contentType(): string {
    return "text/csv";
  }
}

// Context: a SINGLE serializer strategy, injected, delegated to.
export class ExportService {
  private serializer: Serializer;

  constructor(serializer: Serializer) {
    this.serializer = serializer;
  }

  export(record: Record<string, unknown>): { body: string; type: string } {
    return {
      body: this.serializer.serialize(record),
      type: this.serializer.contentType(),
    };
  }
}
