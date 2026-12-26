export class ByteLRU {
  private maxBytes: number;
  private map: Map<string, string> = new Map();
  public totalBytes = 0;

  constructor(maxBytes: number) {
    this.maxBytes = maxBytes;
  }

  get(key: string): string | undefined {
    return this.map.get(key);
  }

  set(key: string, value: string): void {
    this.map.set(key, value);
    this.totalBytes += value.length;
  }
}
