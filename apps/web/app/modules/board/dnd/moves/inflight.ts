/** Per-task in-flight write counter shared by flat and Planned move flows.
 *  Concurrent writes on the same task must not release the lock/reconcile
 *  gate until the last one settles. */
export class InFlightCounter {
  private readonly counts = new Map<string, number>();

  get total(): number {
    let total = 0;
    for (const count of this.counts.values()) total += count;
    return total;
  }

  count(id: string): number {
    return this.counts.get(id) ?? 0;
  }

  add(id: string): void {
    this.counts.set(id, (this.counts.get(id) ?? 0) + 1);
  }

  /** Returns how many writes for `id` remain in flight. */
  remove(id: string): number {
    const next = (this.counts.get(id) ?? 0) - 1;
    if (next > 0) {
      this.counts.set(id, next);
      return next;
    }
    this.counts.delete(id);
    return 0;
  }
}
