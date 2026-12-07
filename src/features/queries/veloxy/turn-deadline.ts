/**
 * Time limits for one Veloxy turn (model stream plus tool calls).
 *
 * A single wall-clock cap cut off healthy turns: up to six tool rounds can
 * each take a query timeout, and local models are slow to start. Instead the
 * turn is stopped when nothing arrives for `idleMs` (each chunk restarts that
 * clock) or when it runs longer than `totalMs` overall. Both timers are
 * cleared when the stream ends, fails or is cancelled.
 */

export type TurnLimits = { idleMs: number; totalMs: number };

/** Idle must outlast the slowest tool call (20s query timeout) plus model time. */
export const CLOUD_TURN_LIMITS: TurnLimits = { idleMs: 45_000, totalMs: 180_000 };
/** Local models can take a long time to read a large prompt before the first token. */
export const LOCAL_TURN_LIMITS: TurnLimits = { idleMs: 120_000, totalMs: 600_000 };

export function turnLimits(isLocal: boolean): TurnLimits {
	return isLocal ? LOCAL_TURN_LIMITS : CLOUD_TURN_LIMITS;
}

export type TurnDeadline = {
	/** Restart the idle clock; call on every bit of progress. */
	touch(): void;
	/** Clear both timers. Safe to call more than once. */
	clear(): void;
};

/** Starts both clocks; `onExpire` runs at most once, when either runs out. */
export function startTurnDeadline(limits: TurnLimits, onExpire: () => void): TurnDeadline {
	let done = false;
	let idleTimer: ReturnType<typeof setTimeout> | undefined;
	const expire = () => {
		if (done) return;
		clear();
		onExpire();
	};
	const totalTimer = setTimeout(expire, limits.totalMs);
	const touch = () => {
		if (done) return;
		if (idleTimer !== undefined) clearTimeout(idleTimer);
		idleTimer = setTimeout(expire, limits.idleMs);
	};
	function clear() {
		done = true;
		clearTimeout(totalTimer);
		if (idleTimer !== undefined) clearTimeout(idleTimer);
	}
	touch();
	return { touch, clear };
}

/** Passes `stream` through, restarting the idle clock on each chunk and clearing it at the end. */
export async function* withTurnDeadline<T>(
	stream: AsyncIterable<T>,
	deadline: TurnDeadline,
): AsyncGenerator<T> {
	try {
		for await (const chunk of stream) {
			deadline.touch();
			yield chunk;
		}
	} finally {
		deadline.clear();
	}
}
