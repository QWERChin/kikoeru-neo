import { deleteReview, putReview } from '../api/index';
import { ApiError } from '../api/errors';
import type { Review, ReviewInput } from '../api/types';
import { expectedReview, type ReviewWrite } from '../review-form';
import { OptimisticStore } from './optimistic.svelte';
import { session } from './session.svelte';

export interface ReviewDeps {
	put(workId: number, body: ReviewInput): Promise<Review>;
	remove(workId: number): Promise<void>;
	/** Identifies the signed-in session, so one account never sees another's reviews. */
	sessionKey(): string | null;
}

export type ReviewResult = { ok: true } | { ok: false; message: string };

/** The user's own reviews, with one optimistic write per work at a time. */
export class ReviewStore extends OptimisticStore<Review | null> {
	#deps: ReviewDeps;

	constructor(deps: ReviewDeps) {
		super(() => deps.sessionKey());
		this.#deps = deps;
	}

	reviewOf(work: { id: number; my_review: Review | null }): Review | null {
		return this.hasOverride(work.id) ? (this.getOverride(work.id) ?? null) : work.my_review;
	}

	ratingOf(work: { id: number; my_rating: number | null }): number | null {
		return this.hasOverride(work.id) ? (this.getOverride(work.id)?.rating ?? null) : work.my_rating;
	}

	isSaving(workId: number): boolean {
		return this.hasPending(workId);
	}

	async save(work: { id: number; my_review: Review | null }, write: ReviewWrite): Promise<ReviewResult> {
		const before = this.reviewOf(work);
		const tx = this.beginWrite(work.id, expectedReview(write, before));
		if (!tx) return { ok: false, message: '上一次保存还没完成' };
		try {
			if (write.kind === 'delete') {
				await this.#deps.remove(work.id);
				this.setOverride(tx.key, null);
			} else {
				this.setOverride(tx.key, await this.#deps.put(work.id, write.body));
			}
			return { ok: true };
		} catch (error) {
			this.setOverride(tx.key, before);
			return { ok: false, message: error instanceof ApiError ? error.message : '请稍后再试' };
		} finally {
			this.finishWrite(tx.key);
		}
	}
}

export const reviews = new ReviewStore({
	put: putReview,
	remove: deleteReview,
	sessionKey: () => session.key
});
