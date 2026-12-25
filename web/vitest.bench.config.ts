import base from './vite.config.ts';

export default {
	...base,
	test: {
		...base.test,
		include: ['src/lib/perf.bench.ts']
	}
};
