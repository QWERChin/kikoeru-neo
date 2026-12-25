import { addFavorite, removeFavorite } from '../api/index';
import { ApiError } from '../api/errors';
import type { WorkSummary } from '../api/types';
import { OptimisticStore } from './optimistic.svelte';
import { session } from './session.svelte';

export interface FavoriteDeps {
	add(workId: number): Promise<void>;
	remove(workId: number): Promise<void>;
	/** Identifies the signed-in session, so one account never sees another's toggles. */
	sessionKey(): string | null;
}

export interface FavoriteFailure {
	workId: number;
	/** What the user tried to do, so the message can say so. */
	wanted: boolean;
	message: string;
}

type FavoriteWork = Pick<WorkSummary, 'id' | 'favorite'>;

/** Favorite state that toggles optimistically and rolls back on failure. */
export class FavoriteStore extends OptimisticStore<boolean> {
	#deps: FavoriteDeps;
	failure = $state<FavoriteFailure | null>(null);

	constructor(deps: FavoriteDeps) {
		super(() => deps.sessionKey());
		this.#deps = deps;
	}

	isFavorite(work: FavoriteWork): boolean {
		return this.getOverride(work.id) ?? work.favorite;
	}

	isPending(workId: number): boolean {
		return this.hasPending(workId);
	}

	/** Resolves to whether the server accepted the change. */
	async toggle(work: FavoriteWork): Promise<boolean> {
		const before = this.isFavorite(work);
		const wanted = !before;
		const tx = this.beginWrite(work.id, wanted);
		if (!tx) return false;
		this.failure = null;
		try {
			await (wanted ? this.#deps.add(work.id) : this.#deps.remove(work.id));
			return true;
		} catch (error) {
			this.setOverride(tx.key, before);
			// A 401 already signed the user out, so a message would only flash.
			if (this.#deps.sessionKey() === tx.sessionKey) {
				const message = error instanceof ApiError ? error.message : '请稍后再试';
				this.failure = { workId: work.id, wanted, message };
			}
			return false;
		} finally {
			this.finishWrite(tx.key);
		}
	}

	dismissFailure(): void {
		this.failure = null;
	}
}

export const favorites = new FavoriteStore({
	add: addFavorite,
	remove: removeFavorite,
	sessionKey: () => session.key
});
