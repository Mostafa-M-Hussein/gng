// TRUE FACTORY: free function `createTransport` returns the `Transport`
// interface; the concrete transport is selected by the `kind` argument.

export interface Transport {
  open(): void;
  write(chunk: Uint8Array): number;
}

class TcpTransport implements Transport {
  constructor(private readonly host: string, private readonly port: number) {}
  open(): void {
    void [this.host, this.port];
  }
  write(chunk: Uint8Array): number {
    return chunk.length;
  }
}

class UnixSocketTransport implements Transport {
  constructor(private readonly path: string) {}
  open(): void {
    void this.path;
  }
  write(chunk: Uint8Array): number {
    return chunk.length;
  }
}

class InMemoryTransport implements Transport {
  open(): void {}
  write(chunk: Uint8Array): number {
    return chunk.length;
  }
}

export interface TransportOptions {
  kind: "tcp" | "unix" | "memory";
  host?: string;
  port?: number;
  path?: string;
}

// Factory: hides the concrete class behind the `Transport` interface.
export function createTransport(opts: TransportOptions): Transport {
  switch (opts.kind) {
    case "tcp":
      return new TcpTransport(opts.host ?? "127.0.0.1", opts.port ?? 8080);
    case "unix":
      return new UnixSocketTransport(opts.path ?? "/tmp/app.sock");
    case "memory":
      return new InMemoryTransport();
  }
}
