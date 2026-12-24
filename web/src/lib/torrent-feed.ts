import type { Torrent } from './api/types.js';

/**
 * `next` with every part that equals the same part of `previous` replaced by it, or
 * `previous` itself when nothing differs. Both must be parsed JSON; `next` is modified.
 */
function reuse<T>(previous: T, next: T): T {
	if (
		previous === next ||
		previous === null ||
		next === null ||
		typeof previous !== 'object' ||
		typeof next !== 'object'
	) {
		return next;
	}

	const before = previous as Record<string, unknown>;
	const after = next as Record<string, unknown>;
	const keys = Object.keys(after);
	let same = keys.length === Object.keys(before).length;

	for (const key of keys) {
		const value = after[key];
		const kept = reuse(before[key], value);

		if (kept !== value) {
			after[key] = kept;
		}

		if (kept !== before[key]) {
			same = false;
		}
	}

	return same ? previous : next;
}

/**
 * The torrent list built from full lists and patches. Torrents and downloads that did not
 * change keep their object identity, so the page only renders the ones that did.
 */
export class TorrentFeed {
	#torrents: Torrent[] = [];
	/** Position of every torrent in the list, by id. */
	#positions = new Map<string, number>();

	/** Replaces the whole list; returns the current one when nothing changed. */
	replace(next: Torrent[]): Torrent[] {
		const previous = this.#torrents;
		let moved = next.length !== previous.length;
		let changed = moved;

		for (let index = 0; index < next.length; index += 1) {
			const id = next[index].torrentId;
			let known: Torrent | undefined = previous[index];

			if (known?.torrentId !== id) {
				moved = true;
				known = previous[this.#positions.get(id) ?? -1];
			}

			if (known) {
				next[index] = reuse(known, next[index]);
			}

			changed ||= next[index] !== previous[index];
		}

		if (moved) {
			this.#positions = new Map(next.map((torrent, index) => [torrent.torrentId, index]));
		}

		if (changed) {
			this.#torrents = next;
		}

		return this.#torrents;
	}

	/**
	 * Replaces the given torrents in place. Returns `null`, leaving the list as it was, when
	 * one of them is not in the list: the patch was made for another list.
	 */
	patch(replacements: readonly Torrent[]): Torrent[] | null {
		const next = this.#torrents.slice();

		for (const torrent of replacements) {
			const position = this.#positions.get(torrent.torrentId);

			if (position === undefined) {
				return null;
			}

			next[position] = reuse(next[position], torrent);
		}

		this.#torrents = next;

		return next;
	}
}
