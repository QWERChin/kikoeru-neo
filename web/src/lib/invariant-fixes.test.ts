import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import detailSample from '../../../contract/m2/work-detail.json';
import runningSample from '../../../contract/m2/task-running.json';
import prepareReadyHls from '../../../contract/m6/prepare-ready-hls.json';
import trackVideo from '../../../contract/m6/track-video.json';
import type { TasksQuery } from './api/query';
import type { Page, PrepareResponse, TaskSnapshot, TrackItem, UserSettings, WorkDetail } from './api/types';
import { ApiError } from './api/errors';
import { DEFAULT_USER_SETTINGS, clampTarget, gainDb } from './player/loudness';
import { TrackLoader, abortError } from './player/prepare';
import { ProgressReporter } from './player/progress-reporter';
import { positionAfterDrag } from './player/subtitle-float.svelte';
import { activeCueIndex, parseVtt } from './player/vtt';
import { foldPeaks } from './player/waveform';
import { SseParser } from './api/sse';
import { LiveTasks, MAX_LIVE_STREAMS } from './stores/live-tasks.svelte';
import { ACTIVITY_PAGE_SIZE, TaskActivity } from './stores/task-activity.svelte';
import type { TaskWatchOptions } from './tasks/task-watch';
import { cachesToDelete } from '../service-worker/caches';

// Mocks for Player, UserSettings, and SubtitlePip invariant tests.
const api = vi.hoisted(() => ({
	prepareTrack: vi.fn(),
	getTask: vi.fn(),
	getSubtitle: vi.fn(async () => 'WEBVTT\n'),
	putProgress: vi.fn(async () => {}),
	finishWork: vi.fn(async () => {}),
	clearProgress: vi.fn(async () => {}),
	getUserSettings: vi.fn(),
	putUserSettings: vi.fn()
}));
const media = vi.hoisted(() => ({
	ensureMediaToken: vi.fn(async () => 'media-token-a'),
	refreshMediaToken: vi.fn(async () => 'media-token-refreshed')
}));
const svelteMocks = vi.hoisted(() => ({
	mount: vi.fn(() => ({ id: 'mounted-view' })),
	unmount: vi.fn(async () => {})
}));

vi.mock('./api/index', async () => ({
	...api,
	ApiError: (await import('./api/errors')).ApiError
}));
vi.mock('./api/media', async (importOriginal) => ({
	...(await importOriginal<typeof import('./api/media')>()),
	ensureMediaToken: media.ensureMediaToken,
	refreshMediaToken: media.refreshMediaToken
}));
vi.mock('svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('svelte')>()),
	mount: svelteMocks.mount,
	unmount: svelteMocks.unmount
}));
vi.mock('./player/SubtitlePipView.svelte', () => ({ default: {} }));

const { Player, STALL_PROBE_MS } = await import('./player/player.svelte');
type MediaHost = import('./player/player.svelte').MediaHost;
const { SubtitlePip } = await import('./player/subtitle-pip.svelte');
const { session } = await import('./stores/session.svelte');
const { userSettings } = await import('./stores/user-settings.svelte');

const detail = detailSample as WorkDetail;
const tr01 = { groupPath: 'mp3/SE有', trackId: 101, positionMs: 0, resumed: false };
const hlsWork: WorkDetail = {
	...detail,
	tracks: [...detail.tracks, trackVideo as TrackItem]
};
const hlsStart = {
	groupPath: '映像',
	trackId: (trackVideo as TrackItem).id,
	positionMs: 0,
	resumed: false
};

function fakeHost() {
	return {
		setSource: vi.fn(),
		clearSource: vi.fn(),
		play: vi.fn(async () => {}),
		pause: vi.fn(),
		seek: vi.fn(),
		setRate: vi.fn(),
		setVolume: vi.fn()
	} satisfies MediaHost;
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (error: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

const settle = () => new Promise((r) => setTimeout(r, 0));

describe('Domain D: Verified Invariant Fixes (INV-D1..D8)', () => {
	beforeEach(() => {
		vi.clearAllMocks();
		api.prepareTrack.mockImplementation(
			async (id: number): Promise<PrepareResponse> => ({
				state: 'ready',
				url: `/api/tracks/${id}/stream`,
				mime_type: 'audio/mpeg'
			})
		);
		api.putProgress.mockResolvedValue(undefined);
		api.clearProgress.mockResolvedValue(undefined);
		media.ensureMediaToken.mockResolvedValue('media-token-a');
		media.refreshMediaToken.mockResolvedValue('media-token-refreshed');
	});

	afterEach(() => {
		vi.useRealTimers();
		vi.unstubAllGlobals();
		session.clear();
	});

	it('INV-D1 (D-CE3): Session.signIn() immediately clears previous account mediaToken, storage, and cover cookie', async () => {
		const storage = new Map<string, string>();
		const cookies: string[] = [];
		vi.stubGlobal('window', {});
		vi.stubGlobal('localStorage', {
			getItem: (k: string) => storage.get(k) ?? null,
			setItem: (k: string, v: string) => {
				storage.set(k, v);
			},
			removeItem: (k: string) => {
				storage.delete(k);
			}
		});
		vi.stubGlobal('document', {
			set cookie(v: string) {
				cookies.push(v);
			}
		});
		vi.stubGlobal('location', { protocol: 'http:' });

		session.signIn('api-token-A', { id: 1, name: 'alice', is_admin: false });
		session.setMediaToken('media-token-A');
		expect(session.mediaToken).toBe('media-token-A');
		expect(storage.get('kikoeru-neo.media-token')).toBe('media-token-A');
		cookies.length = 0;

		// Sign in as Account B without calling clear() first.
		session.signIn('api-token-B', { id: 2, name: 'bob', is_admin: false });

		expect(session.user?.name).toBe('bob');
		expect(session.mediaToken).toBeNull();
		expect(storage.get('kikoeru-neo.media-token')).toBeUndefined();
		expect(cookies).toEqual(['kikoeru-media=; Path=/api/works; SameSite=Strict; Max-Age=0']);
	});

	it('INV-D2 (D-CE1a): Player.endSession()/stop() clears #source and disarms stall timers against late attach and onWaiting', async () => {
		// Account A starts playback before VidstackHost finishes lazy mount.
		const player = new Player({ volumeAdjustable: true, volumeStorage: null });
		player.playWork(detail, tr01);
		await settle();

		// Account A signs out -> endSession() -> stop({ report: false }).
		player.endSession();
		expect(player.work).toBeNull();

		// Late VidstackHost mount must never receive Account A's media URL.
		const host = fakeHost();
		player.attach(host);
		expect(host.setSource).not.toHaveBeenCalled();

		// Stopping an HLS source must also prevent late onWaiting() from re-arming stall probes.
		vi.useFakeTimers();
		api.prepareTrack.mockResolvedValueOnce(prepareReadyHls as PrepareResponse);
		const fetchMock = vi.fn(async () => new Response('', { status: 401 }));
		vi.stubGlobal('fetch', fetchMock);

		const hlsPlayer = new Player({ volumeAdjustable: true, volumeStorage: null });
		hlsPlayer.attach(fakeHost());
		hlsPlayer.playWork(hlsWork, hlsStart);
		await vi.advanceTimersByTimeAsync(0);
		hlsPlayer.onCanPlay();
		fetchMock.mockClear();

		hlsPlayer.endSession();
		hlsPlayer.onWaiting();
		await vi.advanceTimersByTimeAsync(STALL_PROBE_MS * 2);
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it('INV-D3 (D-CE2): Player.onWaiting() stops HLS stall probes once recovery enters terminal error state', async () => {
		vi.useFakeTimers();
		api.prepareTrack.mockResolvedValueOnce(prepareReadyHls as PrepareResponse);
		const fetchMock = vi.fn(async () => new Response('', { status: 401 }));
		vi.stubGlobal('fetch', fetchMock);
		media.refreshMediaToken.mockRejectedValue(new Error('token refresh failed'));

		const player = new Player({ volumeAdjustable: true, volumeStorage: null });
		const host = fakeHost();
		player.attach(host);
		player.playWork(hlsWork, hlsStart);
		await vi.advanceTimersByTimeAsync(0);
		player.onCanPlay();
		player.onPlay();

		// Trigger waiting on HLS source -> first stall probe fails terminally.
		player.onWaiting();
		await vi.advanceTimersByTimeAsync(STALL_PROBE_MS);
		expect(player.load.state).toBe('error');
		expect(player.paused).toBe(true);
		const callsAfterTerminal = fetchMock.mock.calls.length;
		expect(callsAfterTerminal).toBe(2);

		// Stall probe loop must not re-arm in terminal error state.
		await vi.advanceTimersByTimeAsync(STALL_PROBE_MS * 3);
		expect(fetchMock.mock.calls.length).toBe(callsAfterTerminal);

		// Even another waiting event from the element must be ignored in terminal error state.
		player.onWaiting();
		await vi.advanceTimersByTimeAsync(STALL_PROBE_MS * 2);
		expect(fetchMock.mock.calls.length).toBe(callsAfterTerminal);
	});

	it('INV-D4 (D-CE4): Player.clearProgress() stops playback without flushing PUT ahead of DELETE', async () => {
		const order: string[] = [];
		api.putProgress.mockImplementation(async () => {
			order.push('put');
		});
		api.clearProgress.mockImplementation(async () => {
			order.push('delete');
		});

		const player = new Player({ volumeAdjustable: true, volumeStorage: null });
		const host = fakeHost();
		player.attach(host);
		player.playWork(detail, tr01);
		await settle();
		player.onCanPlay();
		player.onPlay();
		player.onTimeUpdate(42);
		await settle();
		order.length = 0;

		await player.clearProgress(detail.id);

		expect(order).toEqual(['delete']);
		expect(player.work).toBeNull();
		expect(host.clearSource).toHaveBeenCalled();
	});

	it('INV-D5 (D-CE6a): Player.onPlay() ignores late play while awaiting source and onError() reconciles #mediaPaused', async () => {
		const player = new Player({ volumeAdjustable: true, volumeStorage: null });
		const host = fakeHost();
		player.attach(host);
		player.playWork(detail, tr01);
		await settle();
		player.onCanPlay();
		player.onPlay();
		host.play.mockClear();

		const nextTrack = deferred<PrepareResponse>();
		api.prepareTrack.mockImplementationOnce(() => nextTrack.promise);

		player.next();
		// User pauses while next track is still preparing.
		player.pause();
		// Late 'play' event arrives from the outgoing source while awaitingSource === true.
		player.onPlay();

		nextTrack.resolve({ state: 'ready', url: '/api/tracks/102/stream', mime_type: 'audio/mpeg' });
		await settle();
		player.onCanPlay();

		// Track 2 must stay paused because user paused during prepare.
		expect(host.play).not.toHaveBeenCalled();
		expect(player.paused).toBe(true);

		// Now verify onError() reconciles #mediaPaused so terminal failure or pause during recovery reports paused.
		vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 401 })));
		media.refreshMediaToken.mockRejectedValueOnce(new Error('token refresh failed'));
		await player.play();
		player.onPlay();
		expect(player.paused).toBe(false);

		player.onError();
		await settle();
		await settle();
		expect(player.load.state).toBe('error');
		expect(player.paused).toBe(true);
	});

	it('INV-D6 (D-CE7): ProgressReporter.#enqueuePut() coalesces consecutive tail PUTs for the same workId', async () => {
		const sent: Array<{ workId: number; positionMs: number }> = [];
		const first = deferred<void>();
		const reporter = new ProgressReporter({
			put: (workId, body) => {
				sent.push({ workId, positionMs: body.position_ms });
				if (sent.length === 1) return first.promise;
				return Promise.resolve();
			},
			finish: async () => {},
			clear: async () => {},
			now: () => 1000
		});

		// Op 0: in-flight put for work 99 so subsequent ops stay queued.
		reporter.flush({ workId: 99, trackId: 1, positionMs: 1000, groupPath: '' });
		// Queue: [put(W1, 10s), put(W2, 5s)]
		reporter.flush({ workId: 1, trackId: 10, positionMs: 10_000, groupPath: '' });
		reporter.flush({ workId: 2, trackId: 20, positionMs: 5_000, groupPath: '' });
		// Consecutive puts for W1 at the tail coalesce into the newest position (40s).
		reporter.flush({ workId: 1, trackId: 10, positionMs: 20_000, groupPath: '' });
		reporter.flush({ workId: 1, trackId: 10, positionMs: 30_000, groupPath: '' });
		reporter.flush({ workId: 1, trackId: 10, positionMs: 40_000, groupPath: '' });

		first.resolve();
		await reporter.idle();

		const w1Puts = sent.filter((s) => s.workId === 1).map((s) => s.positionMs);
		expect(w1Puts).toEqual([10_000, 40_000]);
	});

	it('INV-D7 (D-CE8): parseVtt() skips WebVTT NOTE/STYLE/REGION blocks even when they contain timestamp lines', () => {
		const commentedOnly = 'WEBVTT\n\nNOTE\n00:00:01.000 --> 00:00:02.000\ncommented cue\n';
		expect(parseVtt(commentedOnly)).toEqual([]);

		const mixed = [
			'WEBVTT',
			'',
			'NOTE 00:00:00.500 --> 00:00:01.000',
			'inline note with timing',
			'',
			'NOTE\tcomment header',
			'00:00:01.000 --> 00:00:02.000',
			'multi-line note cue',
			'',
			'STYLE',
			'00:00:02.000 --> 00:00:03.000',
			'not a cue',
			'',
			'REGION',
			'00:00:03.000 --> 00:00:04.000',
			'not a cue',
			'',
			'NOTE1',
			'00:00:05.000 --> 00:00:06.000',
			'real cue with NOTE1 identifier'
		].join('\n');
		expect(parseVtt(mixed)).toEqual([{ start: 5, end: 6, text: 'real cue with NOTE1 identifier' }]);
	});

	it('INV-D8 (D-CE13a/b/d): seekTo rejects non-finite targets, SseParser flushes CR-delimited EOF, and foldPeaks([]) returns zeros', () => {
		// (a) seekTo rejects NaN, Infinity, and -Infinity without poisoning currentTime or host.
		const player = new Player({ volumeAdjustable: true, volumeStorage: null });
		const host = fakeHost();
		player.attach(host);
		player.seekTo(12);
		host.seek.mockClear();

		player.seekTo(Number.NaN);
		player.seekTo(Number.POSITIVE_INFINITY);
		player.seekTo(Number.NEGATIVE_INFINITY);
		expect(player.currentTime).toBe(12);
		expect(host.seek).not.toHaveBeenCalled();

		// (b) SseParser flushes final \r\r terminated event immediately and keeps split CRLF working.
		const crParser = new SseParser();
		expect(crParser.push('event: snapshot\rdata: {"ok":true}\r\r')).toEqual([
			{ event: 'snapshot', data: '{"ok":true}' }
		]);
		const splitCrlf = new SseParser();
		expect(splitCrlf.push('data: one\r')).toEqual([]);
		expect(splitCrlf.push('')).toEqual([]);
		expect(splitCrlf.push('\ndata: two\r\n\r')).toEqual([{ event: 'message', data: 'one\ntwo' }]);
		expect(splitCrlf.push('\ndata: three\r\r')).toEqual([{ event: 'message', data: 'three' }]);

		// (d) foldPeaks on empty Float32Array produces finite zero bars.
		const bars = foldPeaks(new Float32Array(0), 4);
		expect(Array.from(bars)).toEqual([0, 0, 0, 0]);
		expect(bars.every((v) => Number.isFinite(v))).toBe(true);
	});
});

describe('Domain D: Secondary Defect Regression Tests (D-CE5, D-CE10, D-CE11, D-CE12a, D-CE12b)', () => {
	beforeEach(() => {
		vi.clearAllMocks();
	});

	afterEach(() => {
		vi.unstubAllGlobals();
		session.clear();
	});

	it('D-CE5: TrackLoader.#reloadWhenReachable enforces single-flight wait per source generation', async () => {
		let status = 0;
		let sleeps = 0;
		const sources: [string, string, number][] = [];
		const endless = (_ms: number, signal: AbortSignal) => {
			sleeps += 1;
			return new Promise<void>((_, reject) =>
				signal.addEventListener('abort', () => reject(abortError()), { once: true })
			);
		};
		const loader = new TrackLoader({
			prepare: async (id) => ({ state: 'ready', url: `/api/tracks/${id}/stream`, mime_type: 'audio/mpeg' }),
			getTask: async () => runningSample as TaskSnapshot,
			sleep: endless,
			canPlay: () => ['audio/mpeg'],
			mediaToken: async () => 'media-1',
			refreshMediaToken: async () => 'media-2',
			probeStatus: async () => status,
			probePlaylist: async () => ({ status, set: null }),
			setSource: (url, mime, pos) => sources.push([url, mime, pos]),
			onState: () => {},
			now: () => 0
		});

		await loader.load(101, 0);
		// Two concurrent media errors while unreachable must start only one wait loop.
		const first = loader.handleMediaError(5000);
		const second = loader.handleMediaError(5000);
		await settle();
		expect(sleeps).toBe(1);

		// Once reachable again, retryNow wakes the single waiter and reloads once.
		status = 200;
		loader.retryNow();
		await Promise.all([first, second]);
		expect(sources).toEqual([
			['/api/tracks/101/stream?token=media-1', 'audio/mpeg', 0],
			['/api/tracks/101/stream?token=media-1', 'audio/mpeg', 5000]
		]);
	});

	it('D-CE10: SubtitlePip.toggle() guards against double-click during requestWindow()', async () => {
		const winReq = deferred<Window>();
		const requestWindow = vi.fn(() => winReq.promise);
		const pagehideListeners: Array<() => void> = [];
		const close = vi.fn(() => {
			for (const listener of pagehideListeners.splice(0)) listener();
		});
		const fakePipWindow = {
			close,
			document: {
				head: { append: vi.fn() },
				documentElement: { dataset: {} as Record<string, string> },
				body: {},
				title: ''
			},
			addEventListener: vi.fn((event: string, cb: () => void) => {
				if (event === 'pagehide') pagehideListeners.push(cb);
			})
		} as unknown as Window;

		vi.stubGlobal('window', { documentPictureInPicture: { requestWindow } });
		vi.stubGlobal('document', {
			head: { querySelectorAll: () => [] },
			documentElement: { dataset: { accent: 'blue', theme: 'dark' } }
		});

		const pip = new SubtitlePip();
		expect(pip.supported).toBe(true);

		// Double-click while requestWindow() is still pending.
		const first = pip.toggle();
		const second = pip.toggle();
		expect(requestWindow).toHaveBeenCalledTimes(1);

		winReq.resolve(fakePipWindow);
		await Promise.all([first, second]);
		expect(svelteMocks.mount).toHaveBeenCalledTimes(1);
		expect(pip.open).toBe(true);

		// Closing via toggle() closes the window and unmounts the view.
		await pip.toggle();
		expect(close).toHaveBeenCalledTimes(1);
		expect(svelteMocks.unmount).toHaveBeenCalledTimes(1);
		expect(pip.open).toBe(false);

		// A rejected requestWindow() must release the in-flight guard so a retry works.
		requestWindow.mockRejectedValueOnce(new Error('gesture required'));
		await expect(pip.toggle()).rejects.toThrow('gesture required');
		requestWindow.mockResolvedValueOnce(fakePipWindow);
		await pip.toggle();
		expect(pip.open).toBe(true);
		expect(requestWindow).toHaveBeenCalledTimes(3);
	});

	it('D-CE11: UserSettingsStore keeps load error until confirmed and never drops pageSize to null after failed load', async () => {
		session.signIn('token-d11', { id: 11, name: 'alice', is_admin: false });
		api.getUserSettings.mockRejectedValueOnce(new ApiError(500, 'internal_error', '服务器出错了'));
		await userSettings.load();
		expect(userSettings.known).toBe(false);
		expect(userSettings.pageSize).toBe(DEFAULT_USER_SETTINGS.page_size);
		expect(userSettings.error).toContain('播放设置没有读到');

		// Start a save while #confirmed is still unset: error stays until server confirms.
		const firstSave = deferred<UserSettings>();
		api.putUserSettings.mockReturnValueOnce(firstSave.promise);
		const updated: UserSettings = { ...DEFAULT_USER_SETTINGS, page_size: 60 };
		const saving = userSettings.save(updated);
		expect(userSettings.error).toContain('播放设置没有读到');
		expect(userSettings.pageSize).toBe(60);

		// If that save fails, pageSize must fall back to default (40), never drop to null.
		firstSave.reject(new ApiError(500, 'internal_error', '保存失败'));
		await saving;
		expect(userSettings.known).toBe(false);
		expect(userSettings.pageSize).toBe(DEFAULT_USER_SETTINGS.page_size);
		expect(userSettings.error).toContain('没有保存');

		// Once a subsequent save succeeds and sets #confirmed, the error clears.
		api.putUserSettings.mockResolvedValueOnce(updated);
		await userSettings.save(updated);
		expect(userSettings.known).toBe(true);
		expect(userSettings.pageSize).toBe(60);
		expect(userSettings.error).toBeNull();
	});

	it('D-CE12a: LiveTasks releases #streaming slot when a task falls back from SSE to polling', () => {
		const controls = new Map<number, { options: TaskWatchOptions; finish: (s: TaskSnapshot | null) => void }>();
		const watch = vi.fn((id: number, options: TaskWatchOptions) => {
			let finish!: (s: TaskSnapshot | null) => void;
			const finished = new Promise<TaskSnapshot | null>((r) => (finish = r));
			controls.set(id, { options, finish });
			return { close: () => finish(null), finished };
		});

		const live = new LiveTasks({ watch, cancel: vi.fn(async () => {}) });
		for (let id = 1; id <= MAX_LIVE_STREAMS; id++) live.follow(id, `#${id}`);
		expect(watch.mock.calls.map(([, o]) => o.pollOnly)).toEqual(
			Array<boolean>(MAX_LIVE_STREAMS).fill(false)
		);

		// Task 1 falls back from SSE to polling -> frees one SSE slot.
		controls.get(1)!.options.onMode?.('polling');
		expect(live.get(1)?.mode).toBe('polling');

		// Task 4 should now acquire the freed SSE slot, while Task 5 falls back to pollOnly.
		live.follow(MAX_LIVE_STREAMS + 1, '#4');
		live.follow(MAX_LIVE_STREAMS + 2, '#5');
		expect(watch.mock.calls[MAX_LIVE_STREAMS]?.[1].pollOnly).toBe(false);
		expect(watch.mock.calls[MAX_LIVE_STREAMS + 1]?.[1].pollOnly).toBe(true);
		live.closeAll();
	});

	it('D-CE12b: TaskActivity deduplicates scan IDs across shifted pagination pages and state transitions', async () => {
		const mkTask = (
			id: number,
			kind: TaskSnapshot['kind'],
			state: TaskSnapshot['state'],
			createdAt = id
		): TaskSnapshot => ({
			...(runningSample as TaskSnapshot),
			id,
			kind,
			state,
			created_at: createdAt,
			updated_at: createdAt
		});

		const filler = (startId: number, count: number) =>
			Array.from({ length: count }, (_, i) => mkTask(startId - i, 'analysis', 'queued'));

		const listTasks = vi.fn(async ({ state, exclude_kind, page = 1 }: TasksQuery): Promise<Page<TaskSnapshot>> => {
			if (!exclude_kind) {
				return { items: [], page: 1, page_size: ACTIVITY_PAGE_SIZE, total: 0 };
			}
			if (state === 'running') {
				// Scan 60 just transitioned from queued to running between parallel queries.
				return {
					items: [mkTask(60, 'scan', 'running', 60)],
					page: 1,
					page_size: ACTIVITY_PAGE_SIZE,
					total: 1
				};
			}
			// Simulate total shifting between page 1 and page 2 so scan 50 appears on both pages.
			if (page === 1) {
				return {
					items: [mkTask(60, 'scan', 'queued', 60), ...filler(500, 98), mkTask(50, 'scan', 'queued', 50)],
					page: 1,
					page_size: ACTIVITY_PAGE_SIZE,
					total: 102
				};
			}
			return {
				items: [mkTask(50, 'scan', 'queued', 50), mkTask(49, 'scan', 'queued', 49)],
				page: 2,
				page_size: ACTIVITY_PAGE_SIZE,
				total: 103
			};
		});

		const activity = new TaskActivity({ listTasks });
		await activity.refresh();

		expect(activity.scans.map((t) => t.id)).toEqual([60, 50, 49]);
		expect(activity.scans.find((t) => t.id === 60)?.state).toBe('running');
	});
});

describe('Domain D: Exhaustive / Bounded Verification of PROVED Pure Invariants', () => {
	it('INV-D-P1 (D-I4): activeCueIndex matches linear reference oracle across all overlapping cue configurations', () => {
		// Exhaustively verify binary search + reverse scan against linear specification
		// over synthetic sorted cue arrays with overlaps, ties, boundaries, and NaN.
		const cueSets = [
			[],
			[{ start: 0, end: 5, text: 'a' }],
			[
				{ start: 1, end: 10, text: 'outer' },
				{ start: 3, end: 5, text: 'inner' },
				{ start: 3, end: 7, text: 'tie-later' },
				{ start: 8, end: 9, text: 'late' }
			],
			[
				{ start: 0, end: 2, text: 'a' },
				{ start: 2, end: 4, text: 'b' },
				{ start: 4, end: 6, text: 'c' }
			]
		];
		const times = [-1, 0, 0.5, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, Number.NaN, Infinity, -Infinity];
		for (const cues of cueSets) {
			for (const t of times) {
				let expected = -1;
				for (let i = cues.length - 1; i >= 0; i--) {
					const cue = cues[i]!;
					if (cue.start <= t && t < cue.end) {
						expected = i;
						break;
					}
				}
				expect(activeCueIndex(cues, t)).toBe(expected);
			}
		}
	});

	it('INV-D-P2 (D-I6): gainDb strictly obeys true_peak_dbtp + gainDb <= -1 dBTP (and <= 0 when peak null)', () => {
		const targets = [-40, -30, -23, -16, -10, 0, Number.NaN, Infinity];
		const lufsVals: Array<number | null> = [null, -60, -30, -16, -5, 0];
		const peakVals: Array<number | null> = [null, -20, -5, -1, 0, 3];
		for (const rawTarget of targets) {
			const target = clampTarget(rawTarget);
			expect(target).toBeGreaterThanOrEqual(-30);
			expect(target).toBeLessThanOrEqual(-10);
			for (const lufs of lufsVals) {
				for (const peak of peakVals) {
					const db = gainDb({ integrated_lufs: lufs, true_peak_dbtp: peak }, target);
					expect(Number.isFinite(db)).toBe(true);
					if (lufs === null) {
						expect(db).toBe(0);
					} else if (peak !== null) {
						expect(peak + db).toBeLessThanOrEqual(-1 + 1e-9);
					} else {
						expect(db).toBeLessThanOrEqual(0);
					}
				}
			}
		}
	});

	it('INV-D-P3 (D-I5): positionAfterDrag always yields (x, y) in [0, 1]^2 for all finite bounds', () => {
		const dims = [0, 100, 380, 1000];
		const coords = [-500, -1, 0, 50, 500, 2000];
		for (const aw of dims) {
			for (const ah of dims) {
				for (const cw of [0, 100, 380, 500]) {
					for (const ch of [0, 80, 200]) {
						for (const left of coords) {
							for (const top of coords) {
								const pos = positionAfterDrag(
									{ left, top, width: cw, height: ch },
									{ left: 10, top: 20, width: aw, height: ah }
								);
								expect(pos.x).toBeGreaterThanOrEqual(0);
								expect(pos.x).toBeLessThanOrEqual(1);
								expect(pos.y).toBeGreaterThanOrEqual(0);
								expect(pos.y).toBeLessThanOrEqual(1);
								if (aw <= cw) expect(pos.x).toBe(0);
								if (ah <= ch) expect(pos.y).toBe(0);
							}
						}
					}
				}
			}
		}
	});

	it('INV-D-P4 (D-I14): SW cachesToDelete always retains current and previous active cache, never touches foreign caches', () => {
		const all = [
			'kikoeru-app-v1',
			'kikoeru-app-v2',
			'kikoeru-app-v3',
			'kikoeru-app-v4',
			'other-app-cache'
		];
		const complete = new Set(['kikoeru-app-v1', 'kikoeru-app-v2', 'kikoeru-app-v3']);
		const del = cachesToDelete(all, 'kikoeru-app-v4', 'kikoeru-app-v2', complete);
		expect(del).toEqual(['kikoeru-app-v1', 'kikoeru-app-v3']);
		expect(del).not.toContain('kikoeru-app-v4');
		expect(del).not.toContain('kikoeru-app-v2');
		expect(del).not.toContain('other-app-cache');
		// Without previous, keeps newest complete cache and deletes incomplete newer waiting caches.
		const delFallback = cachesToDelete(
			all,
			'kikoeru-app-v4',
			null,
			new Set(['kikoeru-app-v1', 'kikoeru-app-v2'])
		);
		expect(delFallback).toEqual(['kikoeru-app-v1', 'kikoeru-app-v3']);
	});
});
