// Singleton: a plugin registry with a private static instance and getInstance().

interface Plugin {
  name: string;
  activate(): void;
}

export class PluginRegistry {
  private static instance: PluginRegistry;

  private plugins = new Map<string, Plugin>();

  private constructor() {}

  /** Static accessor returning the single registry instance. */
  static getInstance(): PluginRegistry {
    if (!PluginRegistry.instance) {
      PluginRegistry.instance = new PluginRegistry();
    }
    return PluginRegistry.instance;
  }

  register(plugin: Plugin): void {
    this.plugins.set(plugin.name, plugin);
  }

  resolve(name: string): Plugin | undefined {
    return this.plugins.get(name);
  }
}
