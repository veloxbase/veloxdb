import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { startTurnDeadline, turnLimits, withTurnDeadline } from "./turn-deadline";

const limits = { idleMs: 1_000, totalMs: 5_000 };

describe("startTurnDeadline", () => {
	beforeEach(() => vi.useFakeTimers());
	afterEach(() => vi.useRealTimers());

	it("expires after the idle time with no progress", () => {
		const onExpire = vi.fn();
		startTurnDeadline(limits, onExpire);
		vi.advanceTimersByTime(999);
		expect(onExpire).not.toHaveBeenCalled();
		vi.advanceTimersByTime(1);
		expect(onExpire).toHaveBeenCalledTimes(1);
	});

	it("keeps going while progress arrives, until the total cap", () => {
		const onExpire = vi.fn();
		const deadline = startTurnDeadline(limits, onExpire);
		for (let elapsed = 0; elapsed < 4_800; elapsed += 800) {
			vi.advanceTimersByTime(800);
			deadline.touch();
		}
		expect(onExpire).not.toHaveBeenCalled();
		vi.advanceTimersByTime(400);
		expect(onExpire).toHaveBeenCalledTimes(1);
		vi.advanceTimersByTime(10_000);
		expect(onExpire).toHaveBeenCalledTimes(1);
	});

	it("never fires once cleared", () => {
		const onExpire = vi.fn();
		const deadline = startTurnDeadline(limits, onExpire);
		deadline.clear();
		deadline.touch();
		vi.advanceTimersByTime(10_000);
		expect(onExpire).not.toHaveBeenCalled();
	});

	it("gives local endpoints more time", () => {
		expect(turnLimits(true).idleMs).toBeGreaterThan(turnLimits(false).idleMs);
		expect(turnLimits(true).totalMs).toBeGreaterThan(turnLimits(false).totalMs);
	});
});

describe("withTurnDeadline", () => {
	it("touches on every chunk and clears when the stream ends", async () => {
		const deadline = { touch: vi.fn(), clear: vi.fn() };
		async function* source() {
			yield 1;
			yield 2;
		}
		const out: number[] = [];
		for await (const chunk of withTurnDeadline(source(), deadline)) out.push(chunk);
		expect(out).toEqual([1, 2]);
		expect(deadline.touch).toHaveBeenCalledTimes(2);
		expect(deadline.clear).toHaveBeenCalledTimes(1);
	});

	it("clears when the stream fails", async () => {
		const deadline = { touch: vi.fn(), clear: vi.fn() };
		async function* source() {
			yield 1;
			throw new Error("boom");
		}
		await expect(async () => {
			for await (const _ of withTurnDeadline(source(), deadline)) {
				// drain
			}
		}).rejects.toThrow("boom");
		expect(deadline.clear).toHaveBeenCalledTimes(1);
	});
});
