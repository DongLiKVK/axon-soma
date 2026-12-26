export type Listener = (payload?: unknown) => void;

export class EventEmitter {
  private listeners: Map<string, Listener[]> = new Map();

  on(event: string, fn: Listener): void {
    const arr = this.listeners.get(event) ?? [];
    arr.push(fn);
    this.listeners.set(event, arr);
  }

  once(event: string, fn: Listener): void {
    this.on(event, (payload) => {
      this.off(event, fn);
      fn(payload);
    });
  }

  off(event: string, fn: Listener): void {
    const arr = this.listeners.get(event);
    if (!arr) return;
    this.listeners.set(event, arr.filter((item) => item !== fn));
  }

  emit(event: string, payload?: unknown): void {
    const arr = this.listeners.get(event) ?? [];
    for (const fn of arr) {
      fn(payload);
    }
  }
}
