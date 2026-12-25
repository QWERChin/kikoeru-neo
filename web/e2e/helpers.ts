import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { expect, type Page, type TestInfo } from '@playwright/test';

const escapeRegex = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

export async function signIn(page: Page, user: { name: string; password: string }) {
	await page.goto('/login');
	await page.getByRole('textbox', { name: '用户名' }).fill(user.name);
	await page.getByLabel('密码').fill(user.password);
	await page.getByRole('button', { name: '登录' }).click();
	await expect(page.getByRole('heading', { name: '资料库', level: 1 })).toBeVisible();
}

export async function openFolder(page: Page, name: string) {
	const folder = page
		.getByRole('list', { name: '曲目' })
		.getByRole('button', { name: new RegExp(`^${escapeRegex(name)}`) });
	if ((await folder.getAttribute('aria-expanded')) === 'false') await folder.click();
}

export function shotter(prefix: string, fullPage = false) {
	return async (page: Page, testInfo: TestInfo, name: string) => {
		const dir = process.env.KIKOERU_E2E_SCREENSHOTS;
		if (!dir) return;
		mkdirSync(dir, { recursive: true });
		await page.screenshot({
			path: join(dir, `${prefix}-${name}-${testInfo.project.name}.png`),
			...(fullPage ? { fullPage: true } : {})
		});
	};
}
