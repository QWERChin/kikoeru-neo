import type { TrackItem } from './api/types';
import { isPlayable } from './player/queue';

export interface TreeFile {
	type: 'file';
	name: string;
	track: TrackItem;
}

export interface TreeFolder {
	type: 'folder';
	name: string;
	/** Path relative to the work, '' for the root. Matches a queue's group. */
	path: string;
	folders: TreeFolder[];
	files: TreeFile[];
	/** Playable audio and video files in this folder and below. */
	playableCount: number;
	/** Sum of the playable durations below, or null when any is unknown. */
	durationMs: number | null;
	/** True when at least one non-missing file exists in this folder or below. */
	hasDownloads: boolean;
}

function newFolder(name: string, path: string): TreeFolder {
	return {
		type: 'folder',
		name,
		path,
		folders: [],
		files: [],
		playableCount: 0,
		durationMs: 0,
		hasDownloads: false
	};
}

/**
 * Splits the flat, naturally sorted track list on `/` into folders. Folders
 * keep the order in which they first appear and are listed before the files
 * of the same folder, like a file browser.
 */
export function buildTrackTree(tracks: readonly TrackItem[]): TreeFolder {
	const root = newFolder('', '');
	const byPath = new Map<string, TreeFolder>([['', root]]);
	let lastDirPath = '';
	let lastDir = root;

	for (let i = 0; i < tracks.length; i++) {
		const track = tracks[i]!;
		const raw = track.path;
		const lastSlash = raw.lastIndexOf('/');
		let folder: TreeFolder;
		let fileName: string;
		if (lastSlash === -1) {
			folder = root;
			fileName = raw;
		} else if (
			lastSlash > 0 &&
			lastSlash < raw.length - 1 &&
			raw.charCodeAt(0) !== 47 &&
			!raw.includes('//')
		) {
			const dirPath = raw.slice(0, lastSlash);
			fileName = raw.slice(lastSlash + 1);
			if (dirPath === lastDirPath) {
				folder = lastDir;
			} else {
				const cached = byPath.get(dirPath);
				if (cached) {
					folder = cached;
				} else {
					folder = root;
					let start = 0;
					while (start < dirPath.length) {
						let slash = dirPath.indexOf('/', start);
						if (slash === -1) slash = dirPath.length;
						const part = dirPath.slice(start, slash);
						const path = dirPath.slice(0, slash);
						let child = byPath.get(path);
						if (!child) {
							child = newFolder(part, path);
							byPath.set(path, child);
							folder.folders.push(child);
						}
						folder = child;
						start = slash + 1;
					}
				}
				lastDirPath = dirPath;
				lastDir = folder;
			}
		} else {
			const parts = raw.split('/').filter((p) => p !== '');
			fileName = parts.pop() ?? raw;
			folder = root;
			for (const part of parts) {
				const path = folder.path === '' ? part : `${folder.path}/${part}`;
				let child = byPath.get(path);
				if (!child) {
					child = newFolder(part, path);
					byPath.set(path, child);
					folder.folders.push(child);
				}
				folder = child;
			}
		}
		folder.files.push({ type: 'file', name: fileName, track });
	}

	summarize(root);
	return root;
}

function summarize(folder: TreeFolder): void {
	let count = 0;
	let duration: number | null = 0;
	let downloads = false;
	for (let i = 0; i < folder.folders.length; i++) {
		const child = folder.folders[i]!;
		summarize(child);
		count += child.playableCount;
		duration = duration === null || child.durationMs === null ? null : duration + child.durationMs;
		if (child.hasDownloads) downloads = true;
	}
	for (let i = 0; i < folder.files.length; i++) {
		const track = folder.files[i]!.track;
		if (!track.missing) downloads = true;
		if (!isPlayable(track)) continue;
		count += 1;
		duration =
			duration === null || track.duration_ms === null ? null : duration + track.duration_ms;
	}
	folder.playableCount = count;
	folder.durationMs = duration;
	folder.hasDownloads = downloads;
}

/** Paths of a folder and every folder above it, for expanding it on load. */
export function ancestorPaths(groupPath: string): string[] {
	if (groupPath === '') return [];
	const parts = groupPath.split('/');
	return parts.map((_, i) => parts.slice(0, i + 1).join('/'));
}
