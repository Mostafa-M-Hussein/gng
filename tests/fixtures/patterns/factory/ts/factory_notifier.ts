// TRUE FACTORY: NotifierFactory.create returns the `Notifier` INTERFACE,
// constructing one of several concrete channels chosen by the `channel` arg.

export interface Notifier {
  send(to: string, body: string): Promise<void>;
}

class EmailNotifier implements Notifier {
  constructor(private readonly from: string) {}
  async send(to: string, body: string): Promise<void> {
    void [this.from, to, body];
  }
}

class SmsNotifier implements Notifier {
  async send(to: string, body: string): Promise<void> {
    void [to, body];
  }
}

class PushNotifier implements Notifier {
  async send(to: string, body: string): Promise<void> {
    void [to, body];
  }
}

export type Channel = "email" | "sms" | "push";

export class NotifierFactory {
  constructor(private readonly defaultFrom = "noreply@example.com") {}

  // Factory method: return type is the abstraction `Notifier`.
  create(channel: Channel): Notifier {
    switch (channel) {
      case "email":
        return new EmailNotifier(this.defaultFrom);
      case "sms":
        return new SmsNotifier();
      case "push":
        return new PushNotifier();
    }
  }
}
