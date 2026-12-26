export interface Scheduler {
  setTimeout(cb: () => void, ms: number): unknown;
  clearTimeout(id: unknown): void;
}

export function createDebouncer<T>(
  _fn: (arg: T) => void,
  _delayMs: number,
  _scheduler: Scheduler,
  _options?: { leading?: boolean },
) {
  throw new Error("not implemented");
}
