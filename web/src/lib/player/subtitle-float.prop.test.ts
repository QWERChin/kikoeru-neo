import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { parse } from 'svelte/compiler';
import { describe, expect, it } from 'vitest';
import { forAll, type Rng } from '../testing/prop';
import {
	DEFAULT_FLOAT_PREFS,
	floatLines,
	positionAfterDrag,
	readFloatPrefs,
	writeFloatPrefs,
	type FloatPrefs,
	type Rect
} from './subtitle-float.svelte';
import { activeCueIndex, type Cue } from './vtt';

function generateSortedCues(rng: Rng): Cue[] {
	const count = rng.int(0, 20);
	const cues: Cue[] = [];
	for (let i = 0; i < count; i++) {
		const start = rng.int(0, 60) / 2;
		// Mix short and long durations so short cues frequently nest inside long ones.
		const duration = rng.bool(0.35) ? rng.int(10, 40) / 2 : rng.int(1, 8) / 2;
		cues.push({ start, end: start + duration, text: `cue-${i}` });
	}
	cues.sort((a, b) => a.start - b.start);
	return cues;
}

function generateQueryTimes(rng: Rng, cues: readonly Cue[]): number[] {
	const times: number[] = [-1, 0];
	for (const c of cues) {
		times.push(c.start, c.end, c.start + 0.01, c.end + 0.01);
	}
	for (let i = 0; i < 6; i++) times.push(rng.float(-2, 85));
	return times;
}

describe('subtitle float properties (commit 43135621)', () => {
	it('keeps the cue that ENDED last between cues even with arbitrary nested/overlapping cues', () => {
		forAll(
			(rng) => {
				const cues = generateSortedCues(rng);
				const times = generateQueryTimes(rng, cues);
				return { cues, times };
			},
			({ cues, times }) => {
				for (const time of times) {
					const actual = floatLines(cues, time);

					// Independent reference specification over all cues:
					const firstUpcoming = cues.find((c) => c.start > time) ?? null;
					expect(actual.next).toBe(firstUpcoming?.text ?? null);

					const activeIdx = activeCueIndex(cues, time);
					if (activeIdx >= 0) {
						expect(actual.spoken).toBe(true);
						expect(actual.current).toBe(cues[activeIdx]!.text);
					} else {
						expect(actual.spoken).toBe(false);
						// Every cue that started <= time has ended. The one with maximum
						// `end` (breaking ties by latest index) must be shown.
						let expectedLast: Cue | null = null;
						for (const cue of cues) {
							if (cue.start <= time && (!expectedLast || cue.end >= expectedLast.end)) {
								expectedLast = cue;
							}
						}
						expect(actual.current).toBe(expectedLast?.text ?? null);
					}
				}
			},
			{ runs: 150, seed: 0x43135621 }
		);
	});

	it('clamps positionAfterDrag to [0, 1] x [0, 1] for every card and area geometry', () => {
		forAll(
			(rng) => {
				const area: Rect = {
					left: rng.float(-500, 500),
					top: rng.float(-500, 500),
					width: rng.float(0, 2000),
					height: rng.float(0, 1500)
				};
				const card: Rect = {
					left: rng.float(-1000, 3000),
					top: rng.float(-1000, 2500),
					width: rng.float(0, 2200),
					height: rng.float(0, 1700)
				};
				return { card, area };
			},
			({ card, area }) => {
				const pos = positionAfterDrag(card, area);
				expect(Number.isFinite(pos.x)).toBe(true);
				expect(Number.isFinite(pos.y)).toBe(true);
				expect(pos.x).toBeGreaterThanOrEqual(0);
				expect(pos.x).toBeLessThanOrEqual(1);
				expect(pos.y).toBeGreaterThanOrEqual(0);
				expect(pos.y).toBeLessThanOrEqual(1);

				// Round-trip when the card fits inside the area and lies within its bounds.
				const freeX = area.width - card.width;
				const freeY = area.height - card.height;
				if (freeX > 0 && card.left >= area.left && card.left <= area.left + freeX) {
					expect(area.left + pos.x * freeX).toBeCloseTo(card.left, 6);
				}
				if (freeY > 0 && card.top >= area.top && card.top <= area.top + freeY) {
					expect(area.top + pos.y * freeY).toBeCloseTo(card.top, 6);
				}
			},
			{ runs: 200, seed: 0x43135622 }
		);
	});

	it('round-trips valid float prefs and safely defaults on corrupt storage inputs', () => {
		forAll(
			(rng) => {
				const valid: FloatPrefs = {
					on: rng.bool(),
					x: rng.float(0, 1),
					y: rng.float(0, 1)
				};
				const corrupt = rng.pick([
					'',
					'{bad json',
					'null',
					'42',
					'[]',
					JSON.stringify({ on: 'yes', x: -0.1, y: 1.1 }),
					JSON.stringify({ on: rng.bool(), x: Number.NaN, y: Infinity })
				]);
				return { valid, corrupt };
			},
			({ valid, corrupt }) => {
				const store = new Map<string, string>();
				const storage = {
					getItem: (k: string) => store.get(k) ?? null,
					setItem: (k: string, v: string) => void store.set(k, v)
				};
				writeFloatPrefs(valid, storage);
				expect(readFloatPrefs(storage)).toEqual(valid);

				const badStorage = {
					getItem: () => corrupt,
					setItem: () => {}
				};
				const recovered = readFloatPrefs(badStorage);
				expect(typeof recovered.on).toBe('boolean');
				expect(recovered.x).toBeGreaterThanOrEqual(0);
				expect(recovered.x).toBeLessThanOrEqual(1);
				expect(recovered.y).toBeGreaterThanOrEqual(0);
				expect(recovered.y).toBeLessThanOrEqual(1);
				if (corrupt === '' || corrupt === '{bad json' || corrupt === 'null' || corrupt === '42') {
					expect(recovered).toEqual(DEFAULT_FLOAT_PREFS);
				}
			},
			{ runs: 100, seed: 0x43135623 }
		);
	});

	it('binds drag cleanup to the conditional card element and lostpointercapture (not component onDestroy)', () => {
		const source = readFileSync(resolve(import.meta.dirname, 'SubtitleFloat.svelte'), 'utf8');
		const ast = parse(source, { modern: true });

		// Walk the modern Svelte 5 AST to find the {#if shown} block and the card element.
		let cardHasAttach = false;
		let cardHasLostPointerCapture = false;
		let cardHasPointerCancel = false;
		let insideShownIf = false;

		function walk(node: unknown): void {
			if (!node || typeof node !== 'object') return;
			const n = node as Record<string, unknown>;
			if (n.type === 'IfBlock') {
				const prev = insideShownIf;
				const test = n.test as Record<string, unknown> | undefined;
				if (test?.type === 'Identifier' && test.name === 'shown') {
					insideShownIf = true;
				}
				walk(n.consequent);
				insideShownIf = prev;
				walk(n.alternate);
				return;
			}
			if (insideShownIf && n.type === 'RegularElement' && n.name === 'div') {
				const attrs = (n.attributes as Array<Record<string, unknown>>) ?? [];
				const isCard = attrs.some(
					(a) =>
						a.type === 'Attribute' &&
						a.name === 'class' &&
						JSON.stringify(a.value).includes('card')
				);
				if (isCard) {
					cardHasAttach = attrs.some((a) => a.type === 'AttachTag');
					cardHasLostPointerCapture = attrs.some(
						(a) => a.type === 'Attribute' && a.name === 'onlostpointercapture'
					);
					cardHasPointerCancel = attrs.some(
						(a) => a.type === 'Attribute' && a.name === 'onpointercancel'
					);
				}
			}
			for (const value of Object.values(n)) {
				if (Array.isArray(value)) {
					for (const item of value) walk(item);
				} else if (value && typeof value === 'object') {
					walk(value);
				}
			}
		}

		walk(ast.fragment);
		expect(source).not.toContain('onDestroy');
		expect(cardHasAttach).toBe(true);
		expect(cardHasLostPointerCapture).toBe(true);
		expect(cardHasPointerCancel).toBe(true);
	});
});
