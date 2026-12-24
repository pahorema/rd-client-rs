import { auth, torrents as torrentsApi } from './api/index.js';
import type { DiskSpaceStatus, RateLimitStatus, Torrent } from './api/types.js';
import { connectEvents } from './events.js';
import { Latest } from './latest.js';

/**
 * Live server state pushed over the event stream. Every update replaces a value whole, so
 * the values are kept raw instead of being proxied deeply on each push.
 */
class LiveState {
	/** Latest torrent list with download statistics; `null` until the first update. */
	torrents = $state.raw<Torrent[] | null>(null);
	diskSpace = $state.raw<DiskSpaceStatus | null>(null);
	rateLimit = $state.raw<RateLimitStatus | null>(null);
	connected = $state(false);
}

export const live = new LiveState();

/**
 * Subscribes to the event stream and loads the monitor states whenever it opens.
 * Returns a function that unsubscribes and clears the state.
 */
export function startLive(): () => void {
	// A pushed state supersedes a read still in flight, whose late reply may be older.
	const diskSpaceReads = new Latest();
	const rateLimitReads = new Latest();

	function read<T>(reads: Latest, load: () => Promise<T>, apply: (status: T) => void) {
		const current = reads.next();

		load()
			.then((status) => {
				if (current()) {
					apply(status);
				}
			})
			.catch(() => undefined);
	}

	const stop = connectEvents({
		update: (torrents) => (live.torrents = torrents),
		diskSpaceStatus: (status) => {
			diskSpaceReads.next();
			live.diskSpace = status;
		},
		rateLimitStatus: (status) => {
			rateLimitReads.next();
			live.rateLimit = status;
		},
		connectionChange: (connected) => {
			live.connected = connected;

			// The stream only pushes the monitor states when they change. Reading them once it
			// is open leaves no gap in which a change could be missed.
			if (connected) {
				read(diskSpaceReads, torrentsApi.diskSpaceStatus, (status) => (live.diskSpace = status));
				read(rateLimitReads, torrentsApi.rateLimitStatus, (status) => (live.rateLimit = status));
			}
		},
		// A refused stream usually means the session expired; this request
		// sends the user to the login or setup page when that is the case.
		rejected: () => void auth.isLoggedIn().catch(() => undefined)
	});

	return () => {
		stop();
		diskSpaceReads.next();
		rateLimitReads.next();
		live.torrents = null;
		live.diskSpace = null;
		live.rateLimit = null;
		live.connected = false;
	};
}
