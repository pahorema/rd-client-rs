/** Leave browser connections available to the event stream and interactive requests. */
const CONCURRENCY = 4;

/** Try every selected item, then report the first failure in selection order. */
export async function runBulk<T>(items: readonly T[], action: (item: T) => Promise<unknown>) {
	let next = 0;
	let firstError: { index: number; reason: unknown } | undefined;

	async function worker() {
		while (next < items.length) {
			const index = next++;

			try {
				await action(items[index]);
			} catch (reason) {
				if (!firstError || index < firstError.index) firstError = { index, reason };
			}
		}
	}

	await Promise.all(Array.from({ length: Math.min(items.length, CONCURRENCY) }, worker));
	if (firstError) throw firstError.reason;
}
