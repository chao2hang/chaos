import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { capToasts, resolveDuration } from './toastDuration.ts';

describe('resolveDuration', () => {
	it('uses success default 4000 when omitted', () => {
		assert.equal(resolveDuration('success'), 4000);
	});
	it('uses info default 5000 when omitted', () => {
		assert.equal(resolveDuration('info'), 5000);
	});
	it('uses warning and error default 0 when omitted', () => {
		assert.equal(resolveDuration('warning'), 0);
		assert.equal(resolveDuration('error'), 0);
	});
	it('honors explicit duration including zero', () => {
		assert.equal(resolveDuration('success', 0), 0);
		assert.equal(resolveDuration('error', 8000), 8000);
	});
});

describe('capToasts', () => {
	const toast = (id: string, duration: number) => ({ id, duration, tone: 'info' as const });

	it('keeps at most `max` toasts', () => {
		let items = [toast('a', 5000)];
		for (const id of ['b', 'c', 'd', 'e']) items = capToasts(items, toast(id, 5000), 4);
		assert.deepEqual(
			items.map((item) => item.id),
			['b', 'c', 'd', 'e']
		);
	});

	it('never evicts a persistent toast while a transient one is on screen', () => {
		// "needs republish" and auth expiry are duration 0; a burst of saved
		// notices must not scroll them away.
		const items = capToasts([toast('needs-republish', 0)], toast('saved', 4000), 4);
		assert.equal(items.length, 2);
		const filled = capToasts(
			capToasts(capToasts(items, toast('s1', 4000), 4), toast('s2', 4000), 4),
			toast('s3', 4000),
			4
		);
		assert.ok(filled.some((item) => item.id === 'needs-republish'));
		assert.equal(filled.length, 4);
	});

	it('drops the oldest when the whole stack is persistent', () => {
		let items = [toast('err-a', 0), toast('err-b', 0), toast('err-c', 0), toast('err-d', 0)];
		items = capToasts(items, toast('err-e', 0), 4);
		assert.equal(items.length, 4);
		assert.equal(items[0].id, 'err-b');
	});

	it('replaces a toast with the same id in place', () => {
		const items = capToasts([toast('a', 5000), toast('b', 0)], toast('a', 0), 4);
		assert.deepEqual(
			items.map((item) => item.id),
			['a', 'b']
		);
		assert.equal(items[0].duration, 0);
	});
});
