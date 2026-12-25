import { SvelteMap, SvelteSet } from 'svelte/reactivity';

/**
 * Session-scoped optimistic overrides with monotonic settle-mark reconciliation.
 * Base for per-work stores whose writes appear across grids and detail pages.
 */
export class OptimisticStore<T> {
	#sessionKey: () => string | null;
	#overrides = new SvelteMap<string, T>();
	#pending = new SvelteSet<string>();
	#settledCount = 0;
	#settledAt = new Map<string, number>();

	constructor(sessionKey: () => string | null) {
		this.#sessionKey = sessionKey;
	}

	protected key(workId: number, sessionKey = this.#sessionKey()): string {
		return `${sessionKey ?? ''}:${workId}`;
	}

	protected hasOverride(workId: number): boolean {
		return this.#overrides.has(this.key(workId));
	}

	protected getOverride(workId: number): T | undefined {
		return this.#overrides.get(this.key(workId));
	}

	protected hasPending(workId: number): boolean {
		return this.#pending.has(this.key(workId));
	}

	protected beginWrite(workId: number, value: T): { key: string; sessionKey: string | null } | null {
		const sessionKey = this.#sessionKey();
		const key = this.key(workId, sessionKey);
		if (this.#pending.has(key)) return null;
		this.#overrides.set(key, value);
		this.#pending.add(key);
		return { key, sessionKey };
	}

	protected setOverride(key: string, value: T): void {
		this.#overrides.set(key, value);
	}

	protected finishWrite(key: string): void {
		this.#pending.delete(key);
		this.#settledCount += 1;
		this.#settledAt.set(key, this.#settledCount);
	}

	/** Taken right before a page requests works, for `reconcile`. */
	mark(): number {
		return this.#settledCount;
	}

	/** Drops overrides superseded by a response requested after the write settled. */
	reconcile<W extends { id: number }>(works: readonly W[], mark: number): void {
		for (const work of works) {
			const key = this.key(work.id);
			const settledAt = this.#settledAt.get(key);
			if (this.#pending.has(key) || settledAt === undefined || settledAt > mark) continue;
			this.#overrides.delete(key);
			this.#settledAt.delete(key);
		}
	}
}
