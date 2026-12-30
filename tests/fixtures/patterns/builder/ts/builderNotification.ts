// True Builder: fluent `this`-returning setters, terminal build() -> Notification.

export interface Notification {
  title: string;
  body: string;
  icon?: string;
  actions: string[];
  silent: boolean;
}

export class NotificationBuilder {
  private title = "";
  private body = "";
  private icon?: string;
  private actions: string[] = [];
  private silent = false;

  withTitle(title: string): this {
    this.title = title;
    return this;
  }

  withBody(body: string): this {
    this.body = body;
    return this;
  }

  withIcon(icon: string): this {
    this.icon = icon;
    return this;
  }

  addAction(action: string): this {
    this.actions.push(action);
    return this;
  }

  setSilent(silent: boolean): this {
    this.silent = silent;
    return this;
  }

  // Terminal method producing the distinct `Notification` product.
  build(): Notification {
    return {
      title: this.title,
      body: this.body,
      icon: this.icon,
      actions: [...this.actions],
      silent: this.silent,
    };
  }
}
