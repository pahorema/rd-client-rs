import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { EventHandlers } from './events.js';
import { live, startLive } from './live.svelte.js';

const api = vi.hoisted(() => ({
	isLoggedIn: vi.fn(),
	diskSpaceStatus: vi.fn(),
	rateLimitStatus: vi.fn()
}));
const stream = vi.hoisted(() => ({ handlers: null as EventHandlers | null, stop: vi.fn() }));

vi.mock('./api/index.js', () => ({
	auth: { isLoggedIn: api.isLoggedIn },
	torrents: { diskSpaceStatus: api.diskSpaceStatus, rateLimitStatus: api.rateLimitStatus }
}));
vi.mock('./events.js', () => ({
	connectEvents: (handlers: EventHandlers) => {
		stream.handlers = handlers;
		return stream.stop;
	}
}));

const paused = { isPaused: true, availableSpaceGB: 3, thresholdGB: 10, lastCheckTime: 'x' };
const limited = { nextDequeueTime: '2030-01-01T00:00:00+00:00', secondsRemaining: 60 };

beforeEach(() => {
	api.isLoggedIn.mockResolvedValue(null);
	api.diskSpaceStatus.mockResolvedValue(null);
	api.rateLimitStatus.mockResolvedValue(null);
});

afterEach(() => {
	vi.clearAllMocks();
});

describe('startLive', () => {
	it('loads the monitor states once the stream is open', async () => {
		api.diskSpaceStatus.mockResolvedValue(paused);
		api.rateLimitStatus.mockResolvedValue(limited);

		const stop = startLive();
		// Read earlier, a change made before the stream opened would never be seen.
		expect(api.diskSpaceStatus).not.toHaveBeenCalled();
		stream.handlers!.connectionChange(true);
		await vi.waitFor(() => expect(live.rateLimit).toEqual(limited));

		expect(live.diskSpace).toEqual(paused);
		stop();
	});

	it('applies pushed events', () => {
		const stop = startLive();
		const handlers = stream.handlers!;

		handlers.update([{ torrentId: 't1' } as never]);
		handlers.diskSpaceStatus(paused);
		handlers.rateLimitStatus(limited);
		handlers.connectionChange(true);

		expect(live.torrents).toEqual([{ torrentId: 't1' }]);
		expect(live.diskSpace).toEqual(paused);
		expect(live.rateLimit).toEqual(limited);
		expect(live.connected).toBe(true);
		stop();
	});

	it('refreshes both monitor states after reconnecting', async () => {
		const stop = startLive();
		stream.handlers!.connectionChange(true);
		stream.handlers!.connectionChange(false);
		api.diskSpaceStatus.mockResolvedValue(paused);
		// A cooldown that started while disconnected is never pushed afterwards.
		api.rateLimitStatus.mockResolvedValue(limited);

		stream.handlers!.connectionChange(true);

		await vi.waitFor(() => expect(live.rateLimit).toEqual(limited));
		expect(live.diskSpace).toEqual(paused);
		expect(api.diskSpaceStatus).toHaveBeenCalledTimes(2);
		expect(api.rateLimitStatus).toHaveBeenCalledTimes(2);
		stop();
	});

	it('keeps a pushed state when an older read replies later', async () => {
		const reply = Promise.withResolvers<typeof limited | null>();
		api.rateLimitStatus.mockReturnValue(reply.promise);
		api.diskSpaceStatus.mockResolvedValue(paused);

		const stop = startLive();
		stream.handlers!.connectionChange(true);
		stream.handlers!.rateLimitStatus(limited);
		reply.resolve(null);
		await vi.waitFor(() => expect(live.diskSpace).toEqual(paused));

		expect(live.rateLimit).toEqual(limited);
		stop();
	});

	it('drops the reply of a read from before the last reconnection', async () => {
		const first = Promise.withResolvers<typeof limited | null>();
		api.rateLimitStatus.mockReturnValueOnce(first.promise).mockResolvedValueOnce(null);

		const stop = startLive();
		stream.handlers!.connectionChange(true);
		stream.handlers!.connectionChange(true);
		first.resolve(limited);
		await first.promise;

		expect(live.rateLimit).toBeNull();
		stop();
	});

	it('drops replies that arrive after stopping', async () => {
		const reply = Promise.withResolvers<typeof paused | null>();
		api.diskSpaceStatus.mockReturnValue(reply.promise);

		const stop = startLive();
		stream.handlers!.connectionChange(true);
		stop();
		reply.resolve(paused);
		await reply.promise;

		expect(live.diskSpace).toBeNull();
	});

	it('rechecks the session when the stream is refused', () => {
		const stop = startLive();

		stream.handlers!.rejected();

		expect(api.isLoggedIn).toHaveBeenCalledTimes(1);
		stop();
	});

	it('clears the state when stopped', () => {
		const stop = startLive();
		stream.handlers!.update([]);
		stream.handlers!.connectionChange(true);

		stop();

		expect(stream.stop).toHaveBeenCalledTimes(1);
		expect(live.torrents).toBeNull();
		expect(live.connected).toBe(false);
	});
});
