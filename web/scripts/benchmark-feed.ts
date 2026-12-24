// Run with `bun scripts/benchmark-feed.ts`. Measures parsing and merging, not DOM rendering.
import type { Torrent } from '../src/lib/api/types.js';
import { TorrentFeed } from '../src/lib/torrent-feed.js';

const rows = 5000;
const changed = 20;
const stamp = '2025-01-01T10:00:00.1234567+00:00';

function frame(step: number) {
	const list = Array.from({ length: rows }, (_, i): Torrent => {
		const progress = i < changed ? step : 0;
		const torrentId = `00000000-0000-0000-0000-${String(i).padStart(12, '0')}`;
		return {
			torrentId,
			hash: i.toString(16).padStart(40, '0'),
			category: 'series',
			downloadAction: 0,
			finishedAction: 0,
			finishedActionDelay: 0,
			hostDownloadAction: 0,
			downloadMinSize: 0,
			includeRegex: null,
			excludeRegex: null,
			downloadManualFiles: null,
			downloadClient: 0,
			added: stamp,
			filesSelected: stamp,
			completed: null,
			fileOrMagnet: null,
			isFile: false,
			priority: null,
			retryCount: 0,
			downloadRetryAttempts: 3,
			torrentRetryAttempts: 1,
			deleteOnError: 0,
			lifetime: 0,
			error: null,
			rdId: `ID${i}`,
			rdName: `Test Show ${i}`,
			rdSize: 2e9,
			rdHost: 'example.test',
			rdSplit: 2000,
			rdProgress: 100,
			rdStatus: 4,
			rdStatusRaw: 'downloaded',
			rdAdded: stamp,
			rdEnded: stamp,
			rdSpeed: null,
			rdSeeders: 5,
			statusText: `Downloading ${progress}%`,
			filesCount: 2,
			downloadsCount: 2,
			files: [],
			downloads: [0, 1].map((d) => ({
				downloadId: `${i}-${d}`,
				torrentId,
				path: `https://example.test/d/${i}${d}`,
				link: `https://cdn.example.test/${i}${d}/file.mkv`,
				added: stamp,
				downloadQueued: stamp,
				downloadStarted: stamp,
				downloadFinished: null,
				unpackingQueued: null,
				unpackingStarted: null,
				unpackingFinished: null,
				completed: null,
				retryCount: 0,
				error: null,
				size: 1e9,
				bytesTotal: 1e9,
				bytesDone: progress * 1e7,
				speed: 1e7
			}))
		};
	});
	return { full: JSON.stringify(list), patch: JSON.stringify(list.slice(0, changed)) };
}

const frames = [frame(1), frame(2)];
for (const mode of ['parse', 'full', 'patch'] as const) {
	const feed = new TorrentFeed();
	let previous = feed.replace(JSON.parse(frames[1].full));
	const times = [];
	let replaced = 0;
	const key = mode === 'patch' ? 'patch' : 'full';
	for (let i = 0; i < 35; i++) {
		const json = frames[i % 2][key];
		const start = performance.now();
		const data: Torrent[] = JSON.parse(json);
		const next = mode === 'parse' ? data : mode === 'patch' ? feed.patch(data) : feed.replace(data);
		if (i >= 5) times.push(performance.now() - start);
		if (!next) throw new Error('unexpected resync');
		replaced = next.filter((t, i) => t !== previous[i]).length;
		previous = next;
	}
	times.sort((a, b) => a - b);
	console.log(
		`${mode}: ${frames[0][key].length} bytes, median ${times[15].toFixed(3)} ms, ${replaced} rows replaced`
	);
}
