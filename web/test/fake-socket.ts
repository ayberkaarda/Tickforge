import type { WebSocketLike } from "@/lib/feed";

/** In-memory WebSocket stand-in: records what the client sends, lets a test push frames. */
export class FakeSocket implements WebSocketLike {
  static all: FakeSocket[] = [];
  readyState = 0;
  sent: unknown[] = [];
  onopen: ((ev: unknown) => void) | null = null;
  onclose: ((ev: unknown) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;

  constructor(readonly url: string) {
    FakeSocket.all.push(this);
  }

  static factory = (url: string) => new FakeSocket(url);

  static last(): FakeSocket {
    return FakeSocket.all[FakeSocket.all.length - 1];
  }

  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }

  push(msg: unknown): void {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }

  send(data: string): void {
    this.sent.push(JSON.parse(data));
  }

  close(): void {
    this.readyState = 3;
  }

  /** Simulate the server dropping the connection. */
  drop(): void {
    this.readyState = 3;
    this.onclose?.({});
  }
}
