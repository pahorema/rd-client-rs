import type { DiskSpaceStatus, RateLimitStatus, Torrent } from './api/types.js';
import { TorrentFeed } from './torrent-feed.js';

/** Callbacks for the server event stream. */
export interface EventHandlers {
	/**
	 * Full torrent list with live download statistics. Torrents that did not change since the
	 * previous call are the same objects.
	 */
	update(torrents: Torrent[]): void;
	diskSpaceStatus(status: DiskSpaceStatus): void;
	rateLimitStatus(status: RateLimitStatus): void;
	/** The stream opened or was interrupted. Changes made while it was closed are not pushed. */
	connectionChange(connected: boolean): void;
	/** The server refused the stream (e.g. the session expired); a retry is scheduled. */
	rejected(): void;
}

/** The subset of `EventSource` the stream needs, so tests can substitute it. */
export interface EventSourceLike {
	readonly readyState: number;
	addEventListener(type: string, listener: (event: MessageEvent) => void): void;
	close(): void;
}

export interface EventStreamOptions {
	url?: string;
	create?: (url: string) => EventSourceLike;
	/** First delay before reopening a stream the server closed, doubled up to `maxRetryDelay`. */
	retryDelay?: number;
	maxRetryDelay?: number;
	/** Emits `online` when the device is back on the network; the window by default. */
	network?: Pick<EventTarget, 'addEventListener' | 'removeEventListener'>;
}

const CLOSED = 2;

// A valid JSON error object is not a list. Never advance the local patch base
// if even one row is missing its identity.
function hasTorrentIds(rows: readonly Torrent[]): boolean {
	return (
		Array.isArray(rows) &&
		rows.every((row) => typeof row?.torrentId === 'string' && row.torrentId.length > 0)
	);
}

/**
 * Subscribes to `Api/Events`. With `delta=1` the server sends the full list (`update`) when
 * the stream opens and whenever torrents are added, removed or reordered, and only the
 * changed torrents (`patch`) otherwise; servers without it send the full list every time.
 *
 * The browser resumes interrupted streams by itself; streams the server refused are reopened
 * with exponential backoff, and a patch that does not fit the list reopens the stream to get
 * the full list again. Returns a function that closes the stream.
 */
export function connectEvents(handlers: EventHandlers, options: EventStreamOptions = {}) {
	const url = options.url ?? 'Api/Events?delta=1';
	const create = options.create ?? ((target: string) => new EventSource(target));
	const initialDelay = options.retryDelay ?? 2000;
	const maxDelay = options.maxRetryDelay ?? 30000;
	const network: EventStreamOptions['network'] = options.network ?? globalThis.window;
	const feed = new TorrentFeed();

	/** The stream in use; events of any other one are ignored. */
	let source: EventSourceLike | null = null;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let delay = initialDelay;

	function close() {
		clearTimeout(timer);
		source?.close();
		source = null;
	}

	function reopen(wait: number) {
		close();
		timer = setTimeout(open, wait);
		handlers.connectionChange(false);
	}

	function open() {
		const current = create(url);
		// A patch only fits the full list sent before it on the same connection.
		let synced = false;
		source = current;

		function on(type: string, handle: (event: MessageEvent) => void) {
			current.addEventListener(type, (event) => {
				if (source === current) {
					handle(event);
				}
			});
		}

		/** Handles the JSON data of an event; `invalid` runs instead when it is malformed. */
		function onData<T>(type: string, handle: (data: T) => void, invalid?: () => void) {
			on(type, (event) => {
				let data: T;

				try {
					data = JSON.parse(event.data) as T;
				} catch {
					invalid?.();
					return;
				}

				handle(data);
			});
		}

		const resync = () => reopen(initialDelay);

		on('open', () => {
			delay = initialDelay;
			synced = false;
			handlers.connectionChange(true);
		});

		on('error', () => {
			if (current.readyState !== CLOSED) {
				handlers.connectionChange(false);
				return;
			}

			reopen(delay);
			delay = Math.min(delay * 2, maxDelay);
			handlers.rejected();
		});

		onData<Torrent[]>(
			'update',
			(torrents) => {
				if (!hasTorrentIds(torrents)) return resync();
				synced = true;
				handlers.update(feed.replace(torrents));
			},
			resync
		);
		onData<Torrent[]>(
			'patch',
			(replacements) => {
				const torrents = synced && hasTorrentIds(replacements) ? feed.patch(replacements) : null;

				if (torrents) {
					handlers.update(torrents);
				} else {
					resync();
				}
			},
			resync
		);
		onData('diskSpaceStatus', handlers.diskSpaceStatus);
		onData('rateLimitStatus', handlers.rateLimitStatus);
	}

	// A connection from before the device went offline may be dead without the browser noticing.
	const online = () => reopen(0);

	network?.addEventListener('online', online);
	open();

	return () => {
		network?.removeEventListener('online', online);
		close();
	};
}
