import { describe, expect, it } from 'vitest';
import type { LyricsLines } from '../api/types';
import { forAllAsync } from '../testing/prop';
import { connectLyrics, type LyricsCommands } from './lyrics-window';

interface Deferred<T> {
	promise: Promise<T>;
	resolve(value: T): void;
	reject(reason: unknown): void;
}

function deferred<T>(): Deferred<T> {
	let resolve!: (value: T) => void;
	let reject!: (reason: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	// Prevent unhandledRejection when a schedule disconnects before awaiting this deferred.
	promise.catch(() => {});
	return { promise, resolve, reject };
}

async function flushMicrotasks(): Promise<void> {
	for (let i = 0; i < 6; i++) await Promise.resolve();
}

function makeLine(tag: string, playing: boolean): LyricsLines {
	return {
		current: `line-${tag}`,
		spoken: playing,
		next: `next-${tag}`,
		title: `title-${tag}`,
		playing
	};
}

type Step =
	| { kind: 'resolveLinesReg' }
	| { kind: 'resolveLockedReg' }
	| { kind: 'rejectLinesReg' }
	| { kind: 'rejectLockedReg' }
	| { kind: 'emitLines'; payload: LyricsLines }
	| { kind: 'emitLocked'; locked: boolean }
	| { kind: 'resolveNow'; payload: LyricsLines | null }
	| { kind: 'rejectNow' }
	| { kind: 'disconnect' };

describe('connectLyrics properties (commit 48ed3557)', () => {
	it('maintains listener-before-query ordering, event-wins freshness, and leak-free disconnect across arbitrary async schedules', async () => {
		await forAllAsync(
			(rng) => {
				const failLinesReg = rng.bool(0.1);
				const failLockedReg = !failLinesReg && rng.bool(0.1);
				const failNow = !failLinesReg && !failLockedReg && rng.bool(0.15);
				const doDisconnect = rng.bool(0.7);
				const eventCount = rng.int(0, 5);
				const lockedCount = rng.int(0, 3);
				const nowPayload = rng.bool(0.8) ? makeLine('now', rng.bool()) : null;

				const steps: Step[] = [
					failLinesReg ? { kind: 'rejectLinesReg' } : { kind: 'resolveLinesReg' },
					failLockedReg ? { kind: 'rejectLockedReg' } : { kind: 'resolveLockedReg' },
					failNow ? { kind: 'rejectNow' } : { kind: 'resolveNow', payload: nowPayload }
				];
				for (let i = 0; i < eventCount; i++) {
					steps.push({ kind: 'emitLines', payload: makeLine(`ev-${i}`, rng.bool()) });
				}
				for (let i = 0; i < lockedCount; i++) {
					steps.push({ kind: 'emitLocked', locked: rng.bool() });
				}
				if (doDisconnect) steps.push({ kind: 'disconnect' });
				return rng.shuffle(steps);
			},
			async (steps) => {
				const linesReg = deferred<() => void>();
				const lockedReg = deferred<() => void>();
				const nowDef = deferred<LyricsLines | null>();

				const handlers: {
					lines: ((lines: LyricsLines) => void) | null;
					locked: ((locked: boolean) => void) | null;
				} = { lines: null, locked: null };
				let linesStopped = 0;
				let lockedStopped = 0;
				let linesRegDone = false;
				let lockedRegDone = false;
				let lyricsNowCalled = false;
				let lyricsNowCalledPrematurely = false;
				let lyricsNowCalledAfterClose = false;
				let disconnected = false;

				const commands: LyricsCommands = {
					onLyricsLines: (handler) => {
						handlers.lines = handler;
						return linesReg.promise;
					},
					onLyricsLocked: (handler) => {
						handlers.locked = handler;
						return lockedReg.promise;
					},
					lyricsNow: () => {
						lyricsNowCalled = true;
						if (!linesRegDone || !lockedRegDone) lyricsNowCalledPrematurely = true;
						if (disconnected) lyricsNowCalledAfterClose = true;
						return nowDef.promise;
					}
				};

				const deliveredLines: Array<LyricsLines | null> = [];
				const deliveredLocked: boolean[] = [];
				const errors: unknown[] = [];
				let sawPushBeforeNowResolved = false;
				let nowSettled = false;

				const disconnect = connectLyrics(commands, {
					lines: (l) => deliveredLines.push(l),
					locked: (v) => deliveredLocked.push(v),
					error: (e) => errors.push(e)
				});

				// Model tracking of expected deliveries:
				const expectedLines: Array<LyricsLines | null> = [];
				const expectedLocked: boolean[] = [];
				let regFailed = false;
				let nowResolvedValue: { has: boolean; value: LyricsLines | null } = {
					has: false,
					value: null
				};
				let nowRejected = false;
				let linesListenerActive = true;
				let lockedListenerActive = true;

				const stopLines = () => {
					linesStopped++;
					linesListenerActive = false;
				};
				const stopLocked = () => {
					lockedStopped++;
					lockedListenerActive = false;
				};

				for (const step of steps) {
					switch (step.kind) {
						case 'resolveLinesReg':
							linesRegDone = true;
							linesReg.resolve(stopLines);
							break;
						case 'resolveLockedReg':
							lockedRegDone = true;
							lockedReg.resolve(stopLocked);
							break;
						case 'rejectLinesReg':
							regFailed = true;
							linesReg.reject(new Error('lines-reg-failed'));
							break;
						case 'rejectLockedReg':
							regFailed = true;
							lockedReg.reject(new Error('locked-reg-failed'));
							break;
						case 'emitLines':
							// A shell event can only arrive if the handler was registered and not yet stopped.
							if (handlers.lines && linesListenerActive) {
								if (!nowSettled) sawPushBeforeNowResolved = true;
								handlers.lines(step.payload);
								expectedLines.push(step.payload);
							}
							break;
						case 'emitLocked':
							if (handlers.locked && lockedListenerActive) {
								handlers.locked(step.locked);
								expectedLocked.push(step.locked);
							}
							break;
						case 'resolveNow':
							nowResolvedValue = { has: true, value: step.payload };
							nowDef.resolve(step.payload);
							break;
						case 'rejectNow':
							nowRejected = true;
							nowDef.reject(new Error('now-failed'));
							break;
						case 'disconnect':
							disconnected = true;
							disconnect();
							break;
					}
					await flushMicrotasks();
					if (
						!nowSettled &&
						linesRegDone &&
						lockedRegDone &&
						!regFailed &&
						lyricsNowCalled &&
						nowResolvedValue.has
					) {
						nowSettled = true;
						if (!disconnected && !sawPushBeforeNowResolved) {
							expectedLines.push(nowResolvedValue.value);
						}
					}
				}

				await flushMicrotasks();

				// Invariant 1: lyricsNow is NEVER called before BOTH listeners finish registering.
				expect(lyricsNowCalledPrematurely).toBe(false);
				// Invariant 2: lyricsNow is NEVER called if disconnected before registration completed.
				expect(lyricsNowCalledAfterClose).toBe(false);
				// Invariant 3: Exact delivered lines match the event-wins / no-stale-overwrite model.
				expect(deliveredLines).toEqual(expectedLines);
				expect(deliveredLocked).toEqual(expectedLocked);
				// Invariant 4: If disconnected and both registrations succeeded, both unlisten callbacks ran.
				if (disconnected && linesRegDone && lockedRegDone && !regFailed) {
					expect(linesStopped).toBe(1);
					expect(lockedStopped).toBe(1);
				}
				// Invariant 5: Rejections from registration or active lyricsNow reach on.error.
				if (regFailed || (lyricsNowCalled && nowRejected)) {
					expect(errors.length).toBeGreaterThanOrEqual(1);
				} else {
					expect(errors).toEqual([]);
				}
			},
			{ runs: 250, seed: 0x48ed3557 }
		);
	});
});
