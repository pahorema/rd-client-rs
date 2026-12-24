import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { connectEvents, type EventHandlers, type EventSourceLike } from './events.js';

class FakeEventSource implements EventSourceLike {
	readyState = 0;
	closed = false;
	private listeners = new Map<string, ((event: MessageEvent) => void)[]>();

	constructor(readonly url: string) {}

	addEventListener(type: string, listener: (event: MessageEvent) => void) {
		this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
	}

	close() {
		this.closed = true;
		this.readyState = 2;
	}

	emit(type: string, data?: string) {
		for (const listener of this.listeners.get(type) ?? []) {
			listener(new MessageEvent(type, { data }));
		}
	}

	open() {
		this.readyState = 1;
		this.emit('open');
	}

	fail(readyState: number) {
		this.readyState = readyState;
		this.emit('error');
	}
}

let sources: FakeEventSource[];
let network: EventTarget;
let handlers: { [K in keyof EventHandlers]: ReturnType<typeof vi.fn> };

function connect(url?: string) {
	return connectEvents(handlers as unknown as EventHandlers, {
		url,
		network,
		create: (url) => {
			const source = new FakeEventSource(url);
			sources.push(source);
			return source;
		},
		retryDelay: 100,
		maxRetryDelay: 300
	});
}

beforeEach(() => {
	vi.useFakeTimers();
	sources = [];
	network = new EventTarget();
	handlers = {
		update: vi.fn(),
		diskSpaceStatus: vi.fn(),
		rateLimitStatus: vi.fn(),
		connectionChange: vi.fn(),
		rejected: vi.fn()
	};
});

afterEach(() => {
	vi.useRealTimers();
});

describe('connectEvents', () => {
	it('asks for incremental updates on the relative event stream', () => {
		connect();

		expect(sources.map((s) => s.url)).toEqual(['Api/Events?delta=1']);
	});

	it('opens a custom address as given', () => {
		connect('Other/Events');

		expect(sources.map((s) => s.url)).toEqual(['Other/Events']);
	});

	it('dispatches the named events with parsed data', () => {
		connect();
		const [source] = sources;

		source.emit('update', '[{"torrentId":"t1"}]');
		source.emit('diskSpaceStatus', '{"isPaused":true}');
		source.emit('rateLimitStatus', '{"nextDequeueTime":null,"secondsRemaining":0}');

		expect(handlers.update).toHaveBeenCalledWith([{ torrentId: 't1' }]);
		expect(handlers.diskSpaceStatus).toHaveBeenCalledWith({ isPaused: true });
		expect(handlers.rateLimitStatus).toHaveBeenCalledWith({
			nextDequeueTime: null,
			secondsRemaining: 0
		});
	});

	it('ignores malformed event data', () => {
		connect();

		sources[0].emit('update', 'not json');

		expect(handlers.update).not.toHaveBeenCalled();
	});

	it('leaves interrupted streams to the browser', () => {
		connect();
		const [source] = sources;

		source.open();
		source.fail(0);
		vi.advanceTimersByTime(1000);
		source.open();

		expect(handlers.connectionChange.mock.calls).toEqual([[true], [false], [true]]);
		expect(handlers.rejected).not.toHaveBeenCalled();
		expect(sources).toHaveLength(1);
	});

	it('reopens a refused stream with growing delays', () => {
		connect();

		sources[0].fail(2);
		expect(handlers.rejected).toHaveBeenCalledTimes(1);
		vi.advanceTimersByTime(99);
		expect(sources).toHaveLength(1);
		vi.advanceTimersByTime(1);
		expect(sources).toHaveLength(2);

		sources[1].fail(2);
		vi.advanceTimersByTime(199);
		expect(sources).toHaveLength(2);
		vi.advanceTimersByTime(1);
		expect(sources).toHaveLength(3);

		sources[2].fail(2);
		vi.advanceTimersByTime(300);
		expect(sources).toHaveLength(4);
	});

	it('resets the delay once a stream opens', () => {
		connect();

		sources[0].fail(2);
		vi.advanceTimersByTime(100);
		sources[1].open();
		sources[1].fail(2);
		vi.advanceTimersByTime(100);

		expect(sources).toHaveLength(3);
	});

	it('stops retrying once disconnected', () => {
		const disconnect = connect();

		sources[0].fail(2);
		disconnect();
		vi.advanceTimersByTime(1000);

		expect(sources).toHaveLength(1);
		expect(sources[0].closed).toBe(true);
	});

	it('ignores events that arrive after disconnecting', () => {
		const disconnect = connect();
		sources[0].open();
		handlers.connectionChange.mockClear();

		disconnect();
		sources[0].emit('update', '[]');
		sources[0].emit('diskSpaceStatus', '{"isPaused":true}');
		sources[0].fail(2);
		network.dispatchEvent(new Event('online'));
		vi.advanceTimersByTime(1000);

		expect(handlers.update).not.toHaveBeenCalled();
		expect(handlers.diskSpaceStatus).not.toHaveBeenCalled();
		expect(handlers.connectionChange).not.toHaveBeenCalled();
		expect(sources).toHaveLength(1);
	});

	it('replaces a stream from before the network came back', () => {
		connect();
		sources[0].open();
		sources[0].emit('update', '[{"torrentId":"t1"}]');

		network.dispatchEvent(new Event('online'));
		vi.advanceTimersByTime(0);

		expect(sources).toHaveLength(2);
		expect(sources[0].closed).toBe(true);
		expect(handlers.connectionChange).toHaveBeenLastCalledWith(false);

		// The replaced stream can no longer change anything.
		sources[1].open();
		sources[0].emit('update', '[]');
		sources[0].fail(2);
		expect(handlers.update).toHaveBeenCalledTimes(1);
		expect(handlers.connectionChange).toHaveBeenLastCalledWith(true);
	});

	it('does not wait for the next retry when the network comes back', () => {
		connect();
		sources[0].fail(2);

		network.dispatchEvent(new Event('online'));
		vi.advanceTimersByTime(0);
		expect(sources).toHaveLength(2);

		sources[1].open();
		vi.advanceTimersByTime(1000);
		expect(sources).toHaveLength(2);
	});
});

describe('incremental updates', () => {
	const full = '[{"torrentId":"t1","rdProgress":1},{"torrentId":"t2","rdProgress":2}]';
	const patch = '[{"torrentId":"t2","rdProgress":3}]';

	it('merges patches into the last full list', () => {
		connect();
		const [source] = sources;
		source.open();
		source.emit('update', full);
		source.emit('patch', patch);

		const [[before], [after]] = handlers.update.mock.calls;
		expect(after).toEqual([
			{ torrentId: 't1', rdProgress: 1 },
			{ torrentId: 't2', rdProgress: 3 }
		]);
		expect(after[0]).toBe(before[0]);
	});

	it('waits for the full list of a resumed stream', () => {
		connect();
		const [source] = sources;
		source.open();
		source.emit('update', full);
		source.fail(0);
		source.open();
		source.emit('update', '[{"torrentId":"t2","rdProgress":2}]');
		source.emit('patch', patch);

		expect(handlers.update).toHaveBeenLastCalledWith([{ torrentId: 't2', rdProgress: 3 }]);
		expect(sources).toHaveLength(1);
	});

	it.each([
		['is for an unknown torrent', '[{"torrentId":"t3"}]'],
		['is a JSON error object', '{"message":"bad gateway"}'],
		['contains a null row', '[null]'],
		['is malformed', '[{"torrentId":']
	])('reopens the stream when a patch %s', (_, data) => {
		connect();
		sources[0].open();
		sources[0].emit('update', full);
		sources[0].emit('patch', data);

		expect(sources[0].closed).toBe(true);
		expect(handlers.update).toHaveBeenCalledTimes(1);
		expect(handlers.connectionChange).toHaveBeenLastCalledWith(false);
		expect(handlers.rejected).not.toHaveBeenCalled();

		vi.advanceTimersByTime(100);
		expect(sources).toHaveLength(2);
		sources[1].open();
		sources[1].emit('update', full);
		sources[1].emit('patch', patch);
		expect(handlers.update.mock.lastCall![0][1]).toEqual({ torrentId: 't2', rdProgress: 3 });
	});

	it('does not accept an invalid full list as the base for future patches', () => {
		connect();
		sources[0].open();
		sources[0].emit('update', '[{"torrentId":"t1"},{}]');
		expect(sources[0].closed).toBe(true);
		expect(handlers.update).not.toHaveBeenCalled();
	});

	it('does not apply a patch to the list of an earlier connection', () => {
		connect();
		const [source] = sources;
		source.open();
		source.emit('update', full);
		source.fail(0);
		source.open();
		source.emit('patch', patch);

		expect(handlers.update).toHaveBeenCalledTimes(1);
		expect(source.closed).toBe(true);
		vi.advanceTimersByTime(100);
		expect(sources).toHaveLength(2);
	});
});
