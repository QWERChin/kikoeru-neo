import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import Waveform from '../components/Waveform.svelte';
import { forAll } from '../testing/prop';
import {
	BAR_PITCH_PX,
	BAR_WIDTH_PX,
	WAVEFORM_PEAKS,
	barCount,
	barsPath,
	decodeWaveform,
	foldPeaks
} from './waveform';

interface ParsedBar {
	x: number;
	yTop: number;
	yBottom: number;
}

function parseBars(path: string): ParsedBar[] {
	const bars: ParsedBar[] = [];
	const re = /M([\d.-]+) ([\d.-]+)V([\d.-]+)/g;
	let match: RegExpExecArray | null;
	while ((match = re.exec(path)) !== null) {
		bars.push({
			x: Number(match[1]),
			yTop: Number(match[2]),
			yBottom: Number(match[3])
		});
	}
	return bars;
}

function extractCssVar(html: string, name: string): number | null {
	const match = new RegExp(`--${name}:\\s*([\\d.eE+-]+)%`).exec(html);
	return match ? Number(match[1]) : null;
}

describe('waveform properties (commit 16aa39b2)', () => {
	it('keeps peaks aligned to their playback fraction at every positive width including ultrawide boxes', () => {
		forAll(
			(rng, i) => {
				// Deliberately oversample widths > 4000px (where barCount > WAVEFORM_PEAKS)
				// alongside narrow and typical desktop widths.
				const width =
					i % 3 === 0
						? rng.int(4002, 20_000)
						: i % 3 === 1
							? rng.int(100, 4001)
							: rng.int(1, 99);
				const height = rng.int(4, 160);
				const peakIndex = rng.int(0, WAVEFORM_PEAKS - 1);
				const amplitude = rng.float(0.05, 1.0);
				return { width, height, peakIndex, amplitude };
			},
			({ width, height, peakIndex, amplitude }) => {
				const count = barCount(width);
				expect(count).toBeGreaterThanOrEqual(1);
				// Never cap barCount at WAVEFORM_PEAKS on wide boxes.
				const expectedCount = Math.max(1, Math.floor((width + (BAR_PITCH_PX - BAR_WIDTH_PX)) / BAR_PITCH_PX));
				expect(count).toBe(expectedCount);
				if (width >= WAVEFORM_PEAKS * BAR_PITCH_PX) {
					expect(count).toBeGreaterThanOrEqual(WAVEFORM_PEAKS);
				}

				const peaks = new Float32Array(WAVEFORM_PEAKS);
				peaks[peakIndex] = amplitude;
				const folded = foldPeaks(peaks, count);
				expect(folded).toHaveLength(count);

				const path = barsPath(folded, width, height);
				const bars = parseBars(path);
				expect(bars).toHaveLength(count);

				// Every bar lies on whole CSS pixels (x = left + i*pitch + 1 -> x - 1 is integer)
				// and the bar group spans the width without shrinking to the centre on wide boxes.
				const first = bars[0]!;
				const last = bars[bars.length - 1]!;
				expect(Number.isInteger(first.x - BAR_WIDTH_PX / 2)).toBe(true);
				if (width >= BAR_WIDTH_PX) {
					const leftEdge = first.x - BAR_WIDTH_PX / 2;
					const rightEdge = last.x + BAR_WIDTH_PX / 2;
					expect(leftEdge).toBeGreaterThanOrEqual(0);
					expect(rightEdge).toBeLessThanOrEqual(width);
					expect(width - (rightEdge - leftEdge)).toBeLessThan(BAR_PITCH_PX * 2);
				}

				// The loudest bars reach the top cap and sit at the impulse's time fraction.
				const expectedTop = Math.round((BAR_WIDTH_PX / 2) * 100) / 100;
				const expectedBottom = Math.round((height - BAR_WIDTH_PX / 2) * 100) / 100;
				const tallest = bars.filter((b) => Math.abs(b.yTop - expectedTop) < 0.02);
				expect(tallest.length).toBeGreaterThanOrEqual(1);
				let allFinite = true;
				let maxBottomErr = 0;
				let minYTop = Infinity;
				let maxYTop = -Infinity;
				for (const bar of bars) {
					if (!Number.isFinite(bar.yBottom) || !Number.isFinite(bar.yTop)) {
						allFinite = false;
						continue;
					}
					const bottomErr = Math.abs(bar.yBottom - expectedBottom);
					if (bottomErr > maxBottomErr) maxBottomErr = bottomErr;
					if (bar.yTop < minYTop) minYTop = bar.yTop;
					if (bar.yTop > maxYTop) maxYTop = bar.yTop;
				}
				expect(allFinite).toBe(true);
				expect(maxBottomErr).toBeLessThan(0.005);
				expect(minYTop).toBeGreaterThanOrEqual(expectedTop - 0.02);
				expect(maxYTop).toBeLessThanOrEqual(expectedBottom + 0.02);

				const meanX = tallest.reduce((sum, b) => sum + b.x, 0) / tallest.length;
				const expectedFraction = (peakIndex + 0.5) / WAVEFORM_PEAKS;
				const tolerance = Math.max(BAR_PITCH_PX / width, 1 / WAVEFORM_PEAKS) + 0.005;
				expect(Math.abs(meanX / width - expectedFraction)).toBeLessThanOrEqual(tolerance);
			},
			{ runs: 150, seed: 0x16aa39b2 }
		);
	});

	it('preserves global maximum and per-bucket maxima in foldPeaks across arbitrary peak arrays and counts', () => {
		forAll(
			(rng) => {
				const raw = new Uint8Array(WAVEFORM_PEAKS);
				for (let i = 0; i < raw.length; i++) raw[i] = rng.int(0, 255);
				const count = rng.int(1, 2500);
				return { raw, count };
			},
			({ raw, count }) => {
				const peaks = decodeWaveform(raw);
				expect(peaks).not.toBeNull();
				const folded = foldPeaks(peaks!, count);
				expect(folded).toHaveLength(count);
				let maxPeak = 0;
				for (const p of peaks!) if (p > maxPeak) maxPeak = p;
				let maxFolded = 0;
				for (const b of folded) if (b > maxFolded) maxFolded = b;
				expect(maxFolded).toBeCloseTo(maxPeak, 6);
			},
			{ runs: 100, seed: 0x16aa39b3 }
		);
	});

	it('renders the Waveform.svelte preview band between playhead and pointer on EITHER side of the playhead', () => {
		const peaks = new Float32Array(WAVEFORM_PEAKS).fill(0.5);
		forAll(
			(rng, i) => {
				const progress = i % 5 === 0 ? rng.float(-0.5, 1.5) : rng.float(0, 1);
				let hover: number | null;
				if (i % 6 === 0) {
					hover = null;
				} else if (i % 3 === 0) {
					// Specifically exercise hovering BEHIND the playhead (the fixed bug).
					hover = rng.float(-0.2, Math.max(0, Math.min(1, progress)));
				} else {
					hover = rng.float(-0.5, 1.5);
				}
				return { progress, hover };
			},
			({ progress, hover }) => {
				const { body } = render(Waveform, { props: { peaks, progress, hover } });
				const clamp = (v: number) => Math.min(1, Math.max(0, v));
				const played = clamp(progress);
				const tint = extractCssVar(body, 'tint');
				const preview = extractCssVar(body, 'preview');

				expect(tint).not.toBeNull();
				if (hover === null) {
					expect(tint!).toBeCloseTo(played * 100, 6);
					expect(preview).toBeNull();
				} else {
					const pointer = clamp(hover);
					const expectedLow = Math.min(played, pointer) * 100;
					const expectedHigh = Math.max(played, pointer) * 100;
					expect(tint!).toBeCloseTo(expectedLow, 6);
					expect(preview).not.toBeNull();
					expect(preview!).toBeCloseTo(expectedHigh, 6);
					// Tint never covers the preview interval [low, high]: even when
					// hovering behind the playhead, preview strictly extends above tint.
					expect(tint!).toBeLessThanOrEqual(preview! + 1e-9);
					if (Math.abs(played - pointer) > 1e-6) {
						expect(preview! - tint!).toBeCloseTo(Math.abs(played - pointer) * 100, 5);
					}
				}
			},
			{ runs: 200, seed: 0x16aa39b4 }
		);
	});
});
