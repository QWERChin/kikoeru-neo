import { readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { forAllAsync } from './prop';

/**
 * Property & structural regression tests for commit d54f5b4e:
 * Keeping Playwright media-token interception registered for the page lifetime
 * with an internal one-shot guard instead of `{ times: 1 }`, which expires the
 * last route handler mid-navigation and can strand Chromium app-asset loads.
 */

interface FakeRoute {
	url: string;
	kind: 'media-token' | 'asset';
	action: 'pending' | 'continued' | 'fulfilled';
	status?: number;
}

describe('login-session route interception invariants (commit d54f5b4e)', () => {
	it('e2e specs never auto-expire media-token routes with `{ times: 1 }`', () => {
		const e2eDir = resolve(import.meta.dirname, '../../../e2e');
		const loginSpec = readFileSync(resolve(e2eDir, 'login-session.spec.ts'), 'utf8');

		// Structural guard against reintroducing the auto-expiring one-shot route.
		expect(loginSpec).not.toMatch(/page\.route\([\s\S]*?times\s*:/);
		expect(loginSpec).toContain('let intercepted = false');
		expect(loginSpec).toContain('await route.continue()');

		// Also verify across all real-backend e2e specs that no route uses `{ times: 1 }`.
		for (const name of readdirSync(e2eDir)) {
			if (!name.endsWith('.spec.ts')) continue;
			const source = readFileSync(resolve(e2eDir, name), 'utf8');
			expect(source, `${name} must not use expiring page.route({ times: ... })`).not.toMatch(
				/page\.route\([\s\S]{0,600}?\btimes\s*:/
			);
		}
	});

	it('holds only the first media-token request while keeping routing active and forwarding all subsequent requests', async () => {
		await forAllAsync(
			(rng) => {
				const tokenCount = rng.int(1, 8);
				const assetCount = rng.int(1, 12);
				const releaseAfter = rng.int(0, tokenCount + assetCount);
				const status = rng.pick([200, 401, 500, 502]);
				const kinds: Array<'media-token' | 'asset'> = [
					...Array<'media-token'>(tokenCount).fill('media-token'),
					...Array<'asset'>(assetCount).fill('asset')
				];
				return { requests: rng.shuffle(kinds), releaseAfter, status };
			},
			async ({ requests, releaseAfter, status }) => {
				// Model of the fixed persistent handler from web/e2e/login-session.spec.ts:
				let routeInstalled = true;
				let intercepted = false;
				const gate: { releaseFirst: (() => void) | null } = { releaseFirst: null };
				const heldRoutes: FakeRoute[] = [];
				const allRoutes: FakeRoute[] = [];

				const dispatch = (kind: 'media-token' | 'asset', idx: number) => {
					const route: FakeRoute = {
						url: kind === 'media-token' ? `/api/auth/media-token?i=${idx}` : `/_app/chunk-${idx}.js`,
						kind,
						action: 'pending'
					};
					allRoutes.push(route);
					if (kind === 'asset') {
						// Asset requests must never see route interception torn down mid-flight.
						expect(routeInstalled).toBe(true);
						route.action = 'continued';
						return;
					}
					if (intercepted) {
						route.action = 'continued';
						return;
					}
					intercepted = true;
					heldRoutes.push(route);
					gate.releaseFirst = () => {
						route.action = 'fulfilled';
						route.status = status;
					};
				};

				for (let i = 0; i < requests.length; i++) {
					dispatch(requests[i]!, i);
					if (i === releaseAfter && gate.releaseFirst) {
						gate.releaseFirst();
						gate.releaseFirst = null;
					}
				}
				if (gate.releaseFirst) gate.releaseFirst();

				const tokenRoutes = allRoutes.filter((r) => r.kind === 'media-token');
				const assetRoutes = allRoutes.filter((r) => r.kind === 'asset');

				// Invariant 1: Route handler stays registered for the entire navigation lifetime.
				expect(routeInstalled).toBe(true);
				// Invariant 2: Exactly one media-token request is intercepted and fulfilled with `status`.
				expect(heldRoutes).toHaveLength(1);
				expect(tokenRoutes[0]!.action).toBe('fulfilled');
				expect(tokenRoutes[0]!.status).toBe(status);
				// Invariant 3: Every subsequent media-token request passes through via route.continue().
				for (const later of tokenRoutes.slice(1)) {
					expect(later.action).toBe('continued');
				}
				// Invariant 4: Zero asset requests are stranded.
				expect(assetRoutes.every((r) => r.action === 'continued')).toBe(true);
			},
			{ runs: 150, seed: 0xd54f5b4e }
		);
	});
});
