export interface SimpleStorage {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

export function memoryStorage(initial: Record<string, string> = {}): SimpleStorage & { data: Record<string, string> } {
	const data = { ...initial };
	return {
		data,
		getItem: (key) => data[key] ?? null,
		setItem: (key, value) => {
			data[key] = value;
		}
	};
}

export const throwingStorage: SimpleStorage = {
	getItem: () => {
		throw new DOMException('blocked', 'SecurityError');
	},
	setItem: () => {
		throw new DOMException('full', 'QuotaExceededError');
	}
};
