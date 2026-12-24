import { expect, it } from 'vitest';
import { runBulk } from './bulk.js';

it('bounds large selections and attempts every item once despite out-of-order failures', async () => {
	const items = Array.from({ length: 5000 }, (_, i) => i);
	const started: number[] = [];
	let active = 0;
	let peak = 0;
	const gate = Promise.withResolvers<void>();
	const result = runBulk(items, async (i) => {
		started.push(i);
		peak = Math.max(peak, ++active);
		try {
			if (i === 0) {
				await gate.promise;
				throw new Error('first in selection');
			}
			if (i === 3) {
				gate.resolve();
				throw new Error('first to finish');
			}
			await Promise.resolve();
		} finally {
			active--;
		}
	});
	await expect(result).rejects.toThrow('first in selection');
	expect(started).toEqual(items);
	expect(active).toBe(0);
	expect(peak).toBeLessThanOrEqual(4);
});
