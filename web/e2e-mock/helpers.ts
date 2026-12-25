import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { expect, type Locator, type Page, type TestInfo } from '@playwright/test';

export async function signIn(page: Page, name = 'admin') {
	await page.goto('/login');
	await page.getByRole('textbox', { name: '用户名' }).fill(name);
	await page.getByLabel('密码').fill('any password');
	await page.getByRole('button', { name: '登录' }).click();
	await expect(page.getByRole('heading', { name: '资料库', level: 1 })).toBeVisible();
}

export async function navigate(page: Page, label: string) {
	await page.getByRole('navigation', { name: '主导航' }).getByRole('link', { name: label, exact: true }).click();
	await expect(page.getByRole('heading', { name: label === '最近播放' ? '最近' : label, level: 1 })).toBeVisible();
}

export async function openSettingsLink(page: Page) {
	await page.locator('a[href="/settings"]:visible').first().click();
	await expect(page.getByRole('heading', { name: '设置', level: 1 })).toBeVisible();
}

export const mockRequests = (page: Page, key: string) =>
	page.evaluate(
		(k) => (globalThis as { __kikoeruMockRequests?: Record<string, number> }).__kikoeruMockRequests?.[k] ?? 0,
		key
	);

export async function box(locator: Locator) {
	const found = await locator.boundingBox();
	if (!found) throw new Error('not rendered');
	return found;
}

export function shotter(
	prefix: string,
	options: { fullPage?: boolean; networkIdle?: boolean; scrollIntoView?: (page: Page) => Locator } = {}
) {
	return async (page: Page, testInfo: TestInfo, name: string, target?: Locator) => {
		const dir = process.env.KIKOERU_MOCK_SCREENSHOTS;
		if (!dir) return;
		mkdirSync(dir, { recursive: true });
		if (options.networkIdle) await page.waitForLoadState('networkidle');
		await (target ?? options.scrollIntoView?.(page))?.scrollIntoViewIfNeeded();
		await page.screenshot({
			path: join(dir, `${prefix}-${name}-${testInfo.project.name}.png`),
			...(options.fullPage ? { fullPage: true } : {})
		});
	};
}
