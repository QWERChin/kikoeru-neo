/**
 * Deterministic seeded property-based testing helper for Vitest.
 * Uses a fast reproducible PRNG (Mulberry32) so failures report exact seeds
 * and replay identically without external npm dependencies.
 */

export interface Rng {
	/** Uniform float in [0, 1). */
	next(): number;
	/** Uniform integer in [min, max] inclusive. */
	int(min: number, max: number): number;
	/** Uniform float in [min, max]. */
	float(min: number, max: number): number;
	bool(trueProbability?: number): boolean;
	pick<T>(items: readonly T[]): T;
	shuffle<T>(items: readonly T[]): T[];
}

export function createRng(seed: number): Rng {
	let state = seed >>> 0;
	const next = (): number => {
		state = (state + 0x6d2b79f5) >>> 0;
		let t = Math.imul(state ^ (state >>> 15), 1 | state);
		t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
	return {
		next,
		int(min: number, max: number): number {
			if (max < min) throw new RangeError(`invalid int range [${min}, ${max}]`);
			return min + Math.floor(next() * (max - min + 1));
		},
		float(min: number, max: number): number {
			return min + next() * (max - min);
		},
		bool(trueProbability = 0.5): boolean {
			return next() < trueProbability;
		},
		pick<T>(items: readonly T[]): T {
			if (items.length === 0) throw new RangeError('cannot pick from empty array');
			return items[Math.floor(next() * items.length)]!;
		},
		shuffle<T>(items: readonly T[]): T[] {
			const copy = items.slice();
			for (let i = copy.length - 1; i > 0; i--) {
				const j = Math.floor(next() * (i + 1));
				const tmp = copy[i]!;
				copy[i] = copy[j]!;
				copy[j] = tmp;
			}
			return copy;
		}
	};
}

export interface PropOptions {
	runs?: number;
	seed?: number;
}

const DEFAULT_RUNS = 200;
const DEFAULT_SEED = 0x51a7c0de;

/**
 * Runs a synchronous property across `runs` deterministic generated cases.
 * On failure, annotates the error with the seed, iteration index, and input.
 */
export function forAll<T>(
	generate: (rng: Rng, iteration: number) => T,
	predicate: (value: T, iteration: number) => void,
	options: PropOptions = {}
): void {
	const runs = options.runs ?? DEFAULT_RUNS;
	const seed = options.seed ?? DEFAULT_SEED;
	const rng = createRng(seed);
	for (let i = 0; i < runs; i++) {
		const value = generate(rng, i);
		try {
			predicate(value, i);
		} catch (error) {
			const detail = safeStringify(value);
			const message = error instanceof Error ? error.message : String(error);
			throw new Error(
				`Property failed on run ${i + 1}/${runs} (seed=${seed}): ${message}\nInput: ${detail}`,
				{ cause: error }
			);
		}
	}
}

/**
 * Runs an asynchronous property across `runs` deterministic generated cases.
 */
export async function forAllAsync<T>(
	generate: (rng: Rng, iteration: number) => T,
	predicate: (value: T, iteration: number) => Promise<void>,
	options: PropOptions = {}
): Promise<void> {
	const runs = options.runs ?? DEFAULT_RUNS;
	const seed = options.seed ?? DEFAULT_SEED;
	const rng = createRng(seed);
	for (let i = 0; i < runs; i++) {
		const value = generate(rng, i);
		try {
			await predicate(value, i);
		} catch (error) {
			const detail = safeStringify(value);
			const message = error instanceof Error ? error.message : String(error);
			throw new Error(
				`Async property failed on run ${i + 1}/${runs} (seed=${seed}): ${message}\nInput: ${detail}`,
				{ cause: error }
			);
		}
	}
}

function safeStringify(value: unknown): string {
	try {
		return JSON.stringify(value, (_k, v) => (v instanceof Float32Array ? Array.from(v) : v));
	} catch {
		return String(value);
	}
}
