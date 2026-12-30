// Singleton: private constructor + private static instance + static getInstance().

export class ConfigService {
  private static instance: ConfigService | null = null;

  private settings: Map<string, string>;

  // Private constructor — external code cannot `new ConfigService()`.
  private constructor() {
    this.settings = new Map();
  }

  /** Static accessor returning the one instance. */
  static getInstance(): ConfigService {
    if (ConfigService.instance === null) {
      ConfigService.instance = new ConfigService();
    }
    return ConfigService.instance;
  }

  get(key: string): string | undefined {
    return this.settings.get(key);
  }

  set(key: string, value: string): void {
    this.settings.set(key, value);
  }
}
