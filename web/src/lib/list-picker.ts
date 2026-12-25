// Searching, ordering and near-duplicate detection for ListPicker, kept out
// of the component so they can be tested on their own.

/** One choice in a ListPicker: a tag, circle or voice actor. */
export interface PickerItem {
	value: string;
	label: string;
	work_count: number;
}

export type PickerOrder = 'count' | 'name';

const collator = new Intl.Collator('zh-CN', { numeric: true });

interface CachedItem {
	label: string;
	norm: string;
	/** `null` when `norm` contains no UTF-16 surrogates (every unit is a code point). */
	codePoints: number[] | null;
}

const normalizedCache = new WeakMap<PickerItem, CachedItem>();

interface ListCache {
	length: number;
	items: readonly PickerItem[];
	labels: string[];
	norms: string[];
	codePoints: (number[] | null)[];
}

const listCache = new WeakMap<readonly PickerItem[], ListCache>();

function getListCache(items: readonly PickerItem[]): ListCache {
	const n = items.length;
	const cached = listCache.get(items);
	if (cached && cached.length === n) {
		// Validate that callers did not replace elements or mutate labels in place.
		for (let i = 0; i < n; i++) {
			const item = items[i]!;
			if (cached.labels[i] !== item.label) {
				const entry = getNormalized(item);
				cached.labels[i] = item.label;
				cached.norms[i] = entry.norm;
				cached.codePoints[i] = entry.codePoints;
			}
		}
		return cached;
	}
	const labels = new Array<string>(n);
	const norms = new Array<string>(n);
	const codePoints = new Array<number[] | null>(n);
	for (let i = 0; i < n; i++) {
		const item = items[i]!;
		const entry = getNormalized(item);
		labels[i] = item.label;
		norms[i] = entry.norm;
		codePoints[i] = entry.codePoints;
	}
	const created: ListCache = { length: n, items, labels, norms, codePoints };
	listCache.set(items, created);
	return created;
}

/**
 * Folds full-width forms, case and spaces, so ＡＳＭＲ, asmr and "A S M R"
 * all compare equal. Names come from DLsite, old imports and manual edits,
 * which disagree on exactly these.
 */
export function normalizeName(name: string): string {
	let ascii = true;
	let needsChange = false;
	for (let i = 0; i < name.length; i++) {
		const c = name.charCodeAt(i);
		if (c >= 0x80) {
			ascii = false;
			break;
		}
		if ((c >= 65 && c <= 90) || c === 32 || (c >= 9 && c <= 13)) {
			needsChange = true;
		}
	}
	if (ascii) {
		if (!needsChange) return name;
		let out = '';
		for (let i = 0; i < name.length; i++) {
			const c = name.charCodeAt(i);
			if (c === 32 || (c >= 9 && c <= 13)) continue;
			out += c >= 65 && c <= 90 ? String.fromCharCode(c + 32) : name[i]!;
		}
		return out;
	}
	return name.normalize('NFKC').toLowerCase().replace(/\s+/gu, '');
}

function toCodePoints(s: string): number[] {
	const cps: number[] = [];
	for (const ch of s) cps.push(ch.codePointAt(0)!);
	return cps;
}

function toCodePointsIfSurrogate(s: string): number[] | null {
	for (let i = 0; i < s.length; i++) {
		if ((s.charCodeAt(i) & 0xf800) === 0xd800) return toCodePoints(s);
	}
	return null;
}

function getNormalized(item: PickerItem): CachedItem {
	const cached = normalizedCache.get(item);
	if (cached && cached.label === item.label) return cached;
	const norm = normalizeName(item.label);
	const entry: CachedItem = { label: item.label, norm, codePoints: toCodePointsIfSurrogate(norm) };
	normalizedCache.set(item, entry);
	return entry;
}

export function filterItems(items: readonly PickerItem[], query: string): PickerItem[] {
	const needle = normalizeName(query);
	if (needle === '') return [...items];
	const { norms } = getListCache(items);
	const out: PickerItem[] = [];
	for (let i = 0; i < items.length; i++) {
		if (norms[i]!.includes(needle)) out.push(items[i]!);
	}
	return out;
}

function byName(a: PickerItem, b: PickerItem): number {
	return collator.compare(a.label, b.label) || a.value.localeCompare(b.value);
}

export function sortItems(items: readonly PickerItem[], order: PickerOrder): PickerItem[] {
	const sorted = [...items];
	sorted.sort(order === 'count' ? (a, b) => b.work_count - a.work_count || byName(a, b) : byName);
	return sorted;
}

let dpPrev = new Int32Array(128);
let dpCurr = new Int32Array(128);

function ensureDpBuffers(size: number): void {
	if (dpPrev.length < size) {
		dpPrev = new Int32Array(size);
		dpCurr = new Int32Array(size);
	}
}

/** Exact edit distance <= 1 for BMP strings without allocating DP buffers. */
function distanceWithinOneStr(a: string, b: string): number {
	const n = a.length;
	const m = b.length;
	if (n === m) {
		let p = 0;
		while (p < n && a.charCodeAt(p) === b.charCodeAt(p)) p++;
		if (p === n) return 0;
		for (let i = p + 1; i < n; i++) {
			if (a.charCodeAt(i) !== b.charCodeAt(i)) return 2;
		}
		return 1;
	}
	const longer = n > m ? a : b;
	const shorter = n > m ? b : a;
	const sLen = shorter.length;
	let p = 0;
	while (p < sLen && longer.charCodeAt(p) === shorter.charCodeAt(p)) p++;
	for (let i = p; i < sLen; i++) {
		if (longer.charCodeAt(i + 1) !== shorter.charCodeAt(i)) return 2;
	}
	return 1;
}

/** Banded Levenshtein distance for BMP strings, giving up once it exceeds `limit`. */
function distanceStr(a: string, b: string, limit: number): number {
	const n = a.length;
	const m = b.length;
	if (Math.abs(n - m) > limit) return limit + 1;
	if (limit === 1) return distanceWithinOneStr(a, b);
	ensureDpBuffers(m + 2);
	let prev = dpPrev;
	let curr = dpCurr;
	const initMax = Math.min(m, limit);
	for (let j = 0; j <= initMax; j++) prev[j] = j;
	if (initMax + 1 <= m) prev[initMax + 1] = limit + 1;
	for (let i = 1; i <= n; i++) {
		const lo = Math.max(1, i - limit);
		const hi = Math.min(m, i + limit);
		curr[lo - 1] = lo === 1 ? i : limit + 1;
		const ai = a.charCodeAt(i - 1);
		let best = limit + 1;
		for (let j = lo; j <= hi; j++) {
			const cost = ai === b.charCodeAt(j - 1) ? 0 : 1;
			const del = prev[j]! + 1;
			const ins = curr[j - 1]! + 1;
			const sub = prev[j - 1]! + cost;
			const v = del < ins ? (del < sub ? del : sub) : ins < sub ? ins : sub;
			curr[j] = v;
			if (v < best) best = v;
		}
		if (hi + 1 <= m) curr[hi + 1] = limit + 1;
		if (best > limit) return limit + 1;
		const tmp = prev;
		prev = curr;
		curr = tmp;
	}
	return prev[m]!;
}

/** Banded Levenshtein distance by code point for strings containing surrogates. */
function distanceCps(a: readonly number[], b: readonly number[], limit: number): number {
	const n = a.length;
	const m = b.length;
	if (Math.abs(n - m) > limit) return limit + 1;
	ensureDpBuffers(m + 2);
	let prev = dpPrev;
	let curr = dpCurr;
	const initMax = Math.min(m, limit);
	for (let j = 0; j <= initMax; j++) prev[j] = j;
	if (initMax + 1 <= m) prev[initMax + 1] = limit + 1;
	for (let i = 1; i <= n; i++) {
		const lo = Math.max(1, i - limit);
		const hi = Math.min(m, i + limit);
		curr[lo - 1] = lo === 1 ? i : limit + 1;
		const ai = a[i - 1]!;
		let best = limit + 1;
		for (let j = lo; j <= hi; j++) {
			const cost = ai === b[j - 1]! ? 0 : 1;
			const del = prev[j]! + 1;
			const ins = curr[j - 1]! + 1;
			const sub = prev[j - 1]! + cost;
			const v = del < ins ? (del < sub ? del : sub) : ins < sub ? ins : sub;
			curr[j] = v;
			if (v < best) best = v;
		}
		if (hi + 1 <= m) curr[hi + 1] = limit + 1;
		if (best > limit) return limit + 1;
		const tmp = prev;
		prev = curr;
		curr = tmp;
	}
	return prev[m]!;
}

/**
 * Items whose name is probably another spelling of `name`: equal once width,
 * case and spaces are folded, one character apart (a traditional or variant
 * form, 耳语 and 耳語), two apart in longer names, or one containing the
 * other. Closest first, then the most used. Single characters only match
 * exactly, since any two would be one edit apart.
 */
export function similarItems(name: string, items: readonly PickerItem[], limit = 8): PickerItem[] {
	const targetNorm = normalizeName(name);
	const targetCps = toCodePointsIfSurrogate(targetNorm);
	const targetLen = targetCps ? targetCps.length : targetNorm.length;
	const { norms, codePoints } = getListCache(items);
	const found: { item: PickerItem; rank: number }[] = [];
	for (let i = 0; i < items.length; i++) {
		const otherNorm = norms[i]!;
		const otherCps = codePoints[i]!;
		if (targetNorm === otherNorm) {
			found.push({ item: items[i]!, rank: 0 });
			continue;
		}
		const otherLen = otherCps ? otherCps.length : otherNorm.length;
		const shorter = targetLen < otherLen ? targetLen : otherLen;
		const allowed = shorter >= 6 ? 2 : shorter >= 2 ? 1 : 0;
		if (allowed > 0 && Math.abs(targetLen - otherLen) <= allowed) {
			const edits =
				targetCps === null && otherCps === null
					? distanceStr(targetNorm, otherNorm, allowed)
					: distanceCps(
							targetCps ?? toCodePoints(targetNorm),
							otherCps ?? toCodePoints(otherNorm),
							allowed
						);
			if (edits <= allowed) {
				found.push({ item: items[i]!, rank: edits });
				continue;
			}
		}
		if (shorter >= 2 && (targetNorm.includes(otherNorm) || otherNorm.includes(targetNorm))) {
			found.push({ item: items[i]!, rank: allowed + 1 });
		}
	}
	found.sort((a, b) => a.rank - b.rank || b.item.work_count - a.item.work_count || byName(a.item, b.item));
	return found.slice(0, limit).map((f) => f.item);
}

/**
 * Splits a label around the first case-insensitive occurrence of the query,
 * for highlighting. A match that only exists after folding width or spaces
 * is not highlighted, since its position in the label is not known.
 */
export function highlight(label: string, query: string): { before: string; match: string; after: string } | null {
	const needle = query.trim().toLowerCase();
	if (needle === '') return null;
	const at = label.toLowerCase().indexOf(needle);
	if (at < 0) return null;
	return { before: label.slice(0, at), match: label.slice(at, at + needle.length), after: label.slice(at + needle.length) };
}
