export type ToastTone = 'info' | 'success' | 'warning' | 'error';

const DEFAULT_DURATION = 5000;
const SUCCESS_DURATION = 4000;
const PERSISTENT_DURATION = 0;

export function resolveDuration(tone: ToastTone, duration?: number): number {
	if (duration !== undefined) return duration;
	if (tone === 'success') return SUCCESS_DURATION;
	if (tone === 'warning' || tone === 'error') return PERSISTENT_DURATION;
	return DEFAULT_DURATION;
}

export type ToastCapItems<T> = { id: string; duration: number } & T;

/**
 * Make room for a new toast without silently dropping something the operator
 * still has to act on.
 *
 * `duration === 0` means "stays until dismissed" — that's how auth expiry,
 * "needs republish" and every failed save are surfaced. Evicting the oldest
 * slot blindly would let a run of transient notices push a live error off
 * screen, so transient toasts go first and persistent ones are only dropped
 * when the whole stack is persistent.
 */
export function capToasts<T extends ToastCapItems<unknown>>(
	items: T[],
	incoming: T,
	max: number
): T[] {
	if (max <= 0) return items;
	const existing = items.findIndex((item) => item.id === incoming.id);
	// Replacing keeps the toast where it was; re-appending would make a toast
	// that keeps updating (update progress) jump to the bottom of the stack.
	const next =
		existing === -1
			? [...items, incoming]
			: items.map((item) => (item.id === incoming.id ? incoming : item));
	while (next.length > max) {
		const transient = next.findIndex((item) => item.duration > 0);
		next.splice(transient === -1 ? 0 : transient, 1);
	}
	return next;
}
