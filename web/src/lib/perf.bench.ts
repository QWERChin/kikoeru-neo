import { performance } from 'node:perf_hooks';
import { describe, expect, it } from 'vitest';
import type { TrackItem } from './api/types';
import { filterItems, similarItems, sortItems, type PickerItem } from './list-picker';
import { floatLines } from './player/subtitle-float.svelte';
import { activeCueIndex, type Cue } from './player/vtt';
import { buildTrackTree } from './track-tree';

// 5,000 synthetic cues spaced 2s apart with 1s gaps (a 2.7-hour drama script).
const CUES: Cue[] = Array.from({ length: 5000 }, (_, i) => ({
	start: i * 2 + 0.5,
	end: i * 2 + 1.5,
	text: `合成台词第 ${i + 1} 句`
}));
const GAP_TIMES: number[] = Array.from({ length: 1000 }, (_, i) => i * 10 + 1.8);

// 4,000 synthetic tags / VAs / circles.
const PICKER_ITEMS: PickerItem[] = Array.from({ length: 4000 }, (_, i) => ({
	value: String(i + 1),
	label:
		i % 25 === 0
			? `ＡＳＭＲ 合成标签 ${i}`
			: i % 10 === 0
				? `耳语 变体 ${i}`
				: `合成条目 ${i} 音轨分类`,
	work_count: (i * 37) % 500
}));

// 2,000 synthetic tracks across 100 nested folders.
const TRACKS: TrackItem[] = Array.from({ length: 2000 }, (_, i) => {
	const top = `group_${Math.floor(i / 200)}`;
	const sub = `sub_${Math.floor((i % 200) / 20)}`;
	return {
		id: i + 1,
		path: `${top}/${sub}/track_${String(i % 20).padStart(2, '0')}.mp3`,
		kind: 'audio',
		size: 1_000_000,
		duration_ms: 180_000,
		has_subtitle: false,
		subtitle_formats: [],
		missing: false,
		video: null,
		loudness: null
	};
});

function measure(name: string, warmup: number, iters: number, fn: () => void): number {
	for (let i = 0; i < warmup; i++) fn();
	const samples: number[] = [];
	for (let i = 0; i < iters; i++) {
		const t0 = performance.now();
		fn();
		samples.push((performance.now() - t0) * 1000);
	}
	samples.sort((a, b) => a - b);
	const mid = samples.length >> 1;
	const medianUs = samples.length % 2 === 0 ? (samples[mid - 1]! + samples[mid]!) / 2 : samples[mid]!;
	const formatted =
		medianUs >= 1000 ? `${(medianUs / 1000).toFixed(2).padStart(9)} ms` : `${medianUs.toFixed(1).padStart(9)} us`;
	console.log(`${name.padEnd(48)} | ${formatted}`);
	return medianUs;
}

describe('frontend hot paths benchmark', () => {
	it('measures all frontend hot paths', () => {
		console.log('=== kikoeru-neo Frontend Performance Benchmark (synthetic) ===');
		console.log(`${'Benchmark'.padEnd(48)} |    Median`);
		console.log('-'.repeat(64));

		measure('activeCueIndex (1k gap lookups / 5k cues)', 5, 25, () => {
			let sum = 0;
			for (const t of GAP_TIMES) sum += activeCueIndex(CUES, t);
			expect(sum).toBe(-GAP_TIMES.length);
		});

		measure('floatLines (1k gap lookups / 5k cues)', 5, 25, () => {
			let ok = 0;
			for (const t of GAP_TIMES) {
				if (floatLines(CUES, t).current !== null) ok++;
			}
			expect(ok).toBe(GAP_TIMES.length);
		});

		measure('list-picker filterItems (20 queries / 4k items)', 3, 15, () => {
			let total = 0;
			for (let i = 0; i < 20; i++) {
				total += filterItems(PICKER_ITEMS, i % 2 === 0 ? 'asmr' : '耳语').length;
			}
			expect(total).toBeGreaterThan(0);
		});

		measure('list-picker sortItems name (4k items)', 3, 15, () => {
			const out = sortItems(PICKER_ITEMS, 'name');
			expect(out.length).toBe(PICKER_ITEMS.length);
		});

		measure('list-picker sortItems count (4k items)', 3, 15, () => {
			const out = sortItems(PICKER_ITEMS, 'count');
			expect(out.length).toBe(PICKER_ITEMS.length);
		});

		measure('list-picker similarItems (4k tags)', 3, 15, () => {
			const out = similarItems('耳语 变体 10', PICKER_ITEMS);
			expect(out.length).toBeGreaterThan(0);
		});

		measure('buildTrackTree (2k tracks / 100 folders)', 3, 25, () => {
			const root = buildTrackTree(TRACKS);
			expect(root.playableCount).toBe(2000);
		});
	});
});
