// NEGATIVE: a map of event NAME -> string (e.g. label/route config). There is
// no collection of listeners and no notify that iterates handlers. Not Observer.

export class EventCatalog {
  // event name -> human label. Plain string config, NOT listener arrays.
  private names: Record<string, string> = {
    click: "Click",
    hover: "Hover",
    submit: "Submit",
  };

  // register a NAME/label, not a listener; nothing is notified
  register(event: string, label: string): void {
    this.names[event] = label;
  }

  labelFor(event: string): string | undefined {
    return this.names[event];
  }
}
