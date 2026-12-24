<script lang="ts">
	import { Button } from '#lib/components/ui/button/index.js';
	import { formatNumber } from '#lib/format.js';

	let {
		remaining,
		onMore
	}: {
		/** Rows that are not rendered yet. */
		remaining: number;
		/** Renders the next rows; runs on click and when the end of the list comes near. */
		onMore: () => void;
	} = $props();

	function whenNear(node: HTMLElement) {
		// An observer only reports changes: a new one per batch also continues when the added
		// rows did not push the end of the list out of range.
		void remaining;
		const observer = new IntersectionObserver(
			(entries) => {
				if (entries.some((entry) => entry.isIntersecting)) {
					onMore();
				}
			},
			{ rootMargin: '800px' }
		);
		observer.observe(node);

		return () => observer.disconnect();
	}
</script>

<div class="flex justify-center" {@attach whenNear}>
	<Button variant="outline" onclick={onMore}>
		Show more ({formatNumber(remaining)} not shown)
	</Button>
</div>
