import { describe, expect, it } from 'vitest';
import type { Torrent } from './api/types.js';
import { TorrentFeed } from './torrent-feed.js';

interface Row {
	torrentId: string;
	rdProgress: number;
	files: never[];
	downloads: { downloadId: string; bytesDone: number }[];
}

function row(id: number, rdProgress = 0, downloads = 2): Row {
	return {
		torrentId: `t${id}`,
		rdProgress,
		files: [],
		downloads: Array.from({ length: downloads }, (_, index) => ({
			downloadId: `t${id}-${index}`,
			bytesDone: 0
		}))
	};
}

/** What the page receives: freshly parsed objects that share nothing with earlier events. */
const parsed = (rows: Row[]) => JSON.parse(JSON.stringify(rows)) as Torrent[];

/** Deterministic pseudo-random integers below `limit` (mulberry32). */
function random(seed: number) {
	return (limit: number) => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
		t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
		return ((t ^ (t >>> 14)) >>> 0) % limit;
	};
}

describe('TorrentFeed', () => {
	it('returns the same list when a full list changes nothing', () => {
		const feed = new TorrentFeed();
		const first = feed.replace(parsed([row(1), row(2)]));

		expect(feed.replace(parsed([row(1), row(2)]))).toBe(first);
	});

	it('keeps unchanged torrents through additions, removals and reordering', () => {
		const feed = new TorrentFeed();
		const [, second, third] = feed.replace(parsed([row(1), row(2), row(3)]));
		const next = feed.replace(parsed([row(3), row(4), row(2, 50)]));

		expect(next).toEqual([row(3), row(4), row(2, 50)]);
		expect(next[0]).toBe(third);
		expect(next[2]).not.toBe(second);
		expect(next[2].downloads).toBe(second.downloads);
	});

	it('replaces only the patched torrents and their changed downloads', () => {
		const feed = new TorrentFeed();
		const before = feed.replace(parsed([row(1), row(2), row(3)]));
		const changed = row(2, 10);
		changed.downloads[1].bytesDone = 5;
		const after = feed.patch(parsed([changed]))!;

		expect(after).not.toBe(before);
		expect(after).toEqual([row(1), changed, row(3)]);
		expect(after[0]).toBe(before[0]);
		expect(after[2]).toBe(before[2]);
		expect(after[1].downloads[0]).toBe(before[1].downloads[0]);
		// The previous list may still be on screen.
		expect(before).toEqual([row(1), row(2), row(3)]);
	});

	it('drops properties and downloads that are gone', () => {
		const feed = new TorrentFeed();
		feed.replace(parsed([{ ...row(1, 0, 3), error: 'Boom' } as Row]));

		expect(feed.patch(parsed([row(1, 0, 1)]))).toEqual([row(1, 0, 1)]);
	});

	it('rejects a patch for another list without applying any of it', () => {
		const feed = new TorrentFeed();
		const before = feed.replace(parsed([row(1), row(2)]));

		expect(feed.patch(parsed([row(1, 99), row(3)]))).toBeNull();
		expect(feed.replace(parsed([row(1), row(2)]))).toBe(before);
	});

	it('finds torrents by their new position after the list changed', () => {
		const feed = new TorrentFeed();
		feed.replace(parsed([row(1), row(2), row(3)]));
		feed.replace(parsed([row(3), row(1)]));

		expect(feed.patch(parsed([row(1, 7)]))).toEqual([row(3), row(1, 7)]);
		expect(feed.patch(parsed([row(2)]))).toBeNull();
	});

	it('matches the server through a long random mix of patches and full lists', () => {
		const pick = random(20250101);
		const feed = new TorrentFeed();
		let nextId = 300;
		let server = Array.from({ length: nextId }, (_, id) => row(id));
		let shown = feed.replace(parsed(server));

		for (let step = 0; step < 1500; step += 1) {
			const changed = new Set<Row>();

			for (let count = pick(6); count >= 0; count -= 1) {
				const index = pick(server.length);
				const current = server[index];
				const replacement = {
					...current,
					rdProgress: pick(101),
					downloads: current.downloads.map((download) =>
						pick(2) ? { ...download, bytesDone: pick(1000) } : download
					)
				};
				changed.delete(current);
				changed.add(replacement);
				server[index] = replacement;
			}

			const structural = pick(10) === 0;

			if (structural) {
				const from = pick(server.length);
				const [moved] = server.splice(from, 1);

				if (pick(2)) {
					server.splice(pick(server.length + 1), 0, moved);
				}

				server = [...server, row(nextId++)];
			}

			const before = new Map(shown.map((torrent) => [torrent.torrentId, torrent]));
			const next = structural ? feed.replace(parsed(server)) : feed.patch(parsed([...changed]));
			const changedIds = new Set([...changed].map((torrent) => torrent.torrentId));

			if (JSON.stringify(next) !== JSON.stringify(server)) {
				expect.fail(`the list differs from the server's after step ${step}`);
			}

			for (const torrent of next!) {
				const known = before.get(torrent.torrentId);

				if (known && known !== torrent && !changedIds.has(torrent.torrentId)) {
					expect.fail(`unchanged ${torrent.torrentId} was replaced in step ${step}`);
				}
			}

			shown = next!;
		}

		expect(shown).toHaveLength(server.length);
	});
});
